//! Pure-Rust async Telnet client (RFC 854 / RFC 1073 NAWS / RFC 1091 TTYPE).
//!
//! Used for legacy servers, network switches, routers, and internal debugging
//! endpoints that do not speak SSH. Zero extra crates required.

use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::net::TcpStream;

/// Connection timeout matching SSH connections.
pub const TELNET_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;
const OPT_TTYPE: u8 = 24;
const OPT_NAWS: u8 = 31;

const TTYPE_IS: u8 = 0;
const TTYPE_SEND: u8 = 1;

/// Connect to a Telnet endpoint with a hard timeout and `TCP_NODELAY`.
pub async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let addr = format!("{host}:{port}");
    let stream = tokio::time::timeout(TELNET_CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| anyhow!("连接 Telnet 超时：{addr}"))?
        .map_err(|e| anyhow!("连接 Telnet 失败（{addr}）：{e}"))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Escape literal `0xFF` (IAC) bytes in outbound terminal data.
pub fn escape_input(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        out.push(b);
        if b == IAC {
            out.push(IAC);
        }
    }
    out
}

/// Encode an RFC 1073 NAWS (window size) subnegotiation packet.
pub fn encode_naws(cols: u16, rows: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(IAC);
    out.push(SB);
    out.push(OPT_NAWS);
    for &b in &cols.to_be_bytes() {
        out.push(b);
        if b == IAC {
            out.push(IAC);
        }
    }
    for &b in &rows.to_be_bytes() {
        out.push(b);
        if b == IAC {
            out.push(IAC);
        }
    }
    out.push(IAC);
    out.push(SE);
    out
}

/// Incremental RFC 854 IAC parser for incoming Telnet byte streams.
pub struct TelnetParser {
    state: ParserState,
    sb_buf: Vec<u8>,
    /// Current terminal size used when replying to `DO NAWS`.
    cols: u16,
    rows: u16,
    /// Whether the remote peer requested NAWS updates.
    naws_enabled: bool,
}

enum ParserState {
    Normal,
    Iac,
    Cmd(u8),
    Subneg,
    SubnegIac,
}

/// Output produced by feeding a chunk into [`TelnetParser`].
pub struct ParsedChunk {
    /// Clean terminal output bytes (with IAC sequences stripped).
    pub data: Vec<u8>,
    /// Protocol negotiation replies to write back to the TCP stream.
    pub replies: Vec<u8>,
}

impl TelnetParser {
    /// Create a new parser with an initial terminal size.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            state: ParserState::Normal,
            sb_buf: Vec::new(),
            cols,
            rows,
            naws_enabled: false,
        }
    }

    /// Update the known terminal dimensions and return a NAWS packet if the
    /// peer has negotiated window-size updates.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Option<Vec<u8>> {
        self.cols = cols;
        self.rows = rows;
        if self.naws_enabled {
            Some(encode_naws(cols, rows))
        } else {
            None
        }
    }

    /// Parse an incoming byte slice into terminal data and negotiation replies.
    pub fn feed(&mut self, input: &[u8]) -> ParsedChunk {
        let mut data = Vec::with_capacity(input.len());
        let mut replies = Vec::new();

        for &b in input {
            match self.state {
                ParserState::Normal => {
                    if b == IAC {
                        self.state = ParserState::Iac;
                    } else {
                        data.push(b);
                    }
                }
                ParserState::Iac => match b {
                    IAC => {
                        data.push(IAC);
                        self.state = ParserState::Normal;
                    }
                    WILL | WONT | DO | DONT => {
                        self.state = ParserState::Cmd(b);
                    }
                    SB => {
                        self.sb_buf.clear();
                        self.state = ParserState::Subneg;
                    }
                    _ => {
                        self.state = ParserState::Normal;
                    }
                },
                ParserState::Cmd(cmd) => {
                    match cmd {
                        DO => match b {
                            OPT_NAWS => {
                                self.naws_enabled = true;
                                replies.extend_from_slice(&[IAC, WILL, OPT_NAWS]);
                                replies.extend_from_slice(&encode_naws(self.cols, self.rows));
                            }
                            OPT_TTYPE => {
                                replies.extend_from_slice(&[IAC, WILL, OPT_TTYPE]);
                            }
                            OPT_SGA => {
                                replies.extend_from_slice(&[IAC, WILL, OPT_SGA]);
                            }
                            _ => {
                                replies.extend_from_slice(&[IAC, WONT, b]);
                            }
                        },
                        WILL => match b {
                            OPT_ECHO | OPT_SGA => {
                                replies.extend_from_slice(&[IAC, DO, b]);
                            }
                            _ => {
                                replies.extend_from_slice(&[IAC, DONT, b]);
                            }
                        },
                        DONT => {
                            if b == OPT_NAWS {
                                self.naws_enabled = false;
                            }
                        }
                        WONT => {}
                        _ => {}
                    }
                    self.state = ParserState::Normal;
                }
                ParserState::Subneg => {
                    if b == IAC {
                        self.state = ParserState::SubnegIac;
                    } else if self.sb_buf.len() < 1024 {
                        self.sb_buf.push(b);
                    }
                }
                ParserState::SubnegIac => {
                    if b == IAC {
                        if self.sb_buf.len() < 1024 {
                            self.sb_buf.push(IAC);
                        }
                        self.state = ParserState::Subneg;
                    } else if b == SE {
                        if self.sb_buf.as_slice() == [OPT_TTYPE, TTYPE_SEND] {
                            replies.extend_from_slice(&[IAC, SB, OPT_TTYPE, TTYPE_IS]);
                            replies.extend_from_slice(b"xterm-256color");
                            replies.extend_from_slice(&[IAC, SE]);
                        }
                        self.sb_buf.clear();
                        self.state = ParserState::Normal;
                    } else {
                        self.sb_buf.clear();
                        self.state = ParserState::Normal;
                    }
                }
            }
        }

        ParsedChunk { data, replies }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_negotiates_naws_ttype_and_unescapes_iac() {
        let mut p = TelnetParser::new(80, 24);
        let input = [
            IAC, DO, OPT_NAWS, IAC, DO, OPT_TTYPE, IAC, SB, OPT_TTYPE, TTYPE_SEND, IAC, SE, IAC,
            WILL, OPT_ECHO, b'h', b'i', IAC, IAC, b'!',
        ];
        let res = p.feed(&input);
        assert_eq!(res.data, vec![b'h', b'i', 0xFF, b'!']);
        assert!(res.replies.starts_with(&[IAC, WILL, OPT_NAWS]));
        assert!(res.replies.windows(14).any(|w| w == b"xterm-256color"));
        assert!(res.replies.ends_with(&[IAC, DO, OPT_ECHO]));

        let naws = p.resize(120, 40).expect("naws enabled");
        assert_eq!(naws, encode_naws(120, 40));
    }

    #[test]
    fn escape_input_doubles_ff() {
        assert_eq!(
            escape_input(&[b'a', 0xFF, b'b']),
            vec![b'a', 0xFF, 0xFF, b'b']
        );
    }
}
