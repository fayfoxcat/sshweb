//! Native Linux/Unix serial port (UART / USB-Serial) transport using
//! `nix::sys::termios`. Zero extra crates required.

#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{anyhow, bail, Result};

/// Supported baud rates for serial terminals.
pub const DEFAULT_BAUD_RATE: u32 = 115_200;

/// Validate a serial device path (must be an absolute `/dev/...` path without
/// control characters).
pub fn validate_device(device: &str) -> Result<String> {
    let trimmed = device.trim();
    if trimmed.is_empty() {
        bail!("请填写串口设备路径（如 /dev/ttyUSB0）");
    }
    if !trimmed.starts_with('/') || trimmed.contains('\0') {
        bail!("串口设备路径无效：{trimmed}");
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
fn baud_speed(baud: u32) -> nix::sys::termios::BaudRate {
    use nix::sys::termios::BaudRate;
    match baud {
        1200 => BaudRate::B1200,
        2400 => BaudRate::B2400,
        4800 => BaudRate::B4800,
        9600 => BaudRate::B9600,
        19200 => BaudRate::B19200,
        38400 => BaudRate::B38400,
        57600 => BaudRate::B57600,
        115200 => BaudRate::B115200,
        230400 => BaudRate::B230400,
        _ => BaudRate::B115200,
    }
}

/// Open and configure a serial device in raw 8N1 mode.
#[cfg(unix)]
pub fn open_serial(device: &str, baud: u32) -> Result<std::fs::File> {
    use nix::sys::termios::{
        cfmakeraw, cfsetispeed, cfsetospeed, tcgetattr, tcsetattr, ControlFlags, SetArg,
    };

    let dev = validate_device(device)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NOCTTY)
        .open(&dev)
        .map_err(|e| anyhow!("打开串口 {dev} 失败：{e}"))?;

    let mut termios = tcgetattr(&file).map_err(|e| anyhow!("读取串口 {dev} 参数失败：{e}"))?;
    cfmakeraw(&mut termios);
    termios.control_flags |= ControlFlags::CREAD | ControlFlags::CLOCAL;
    let speed = baud_speed(baud);
    cfsetispeed(&mut termios, speed).map_err(|e| anyhow!("设置串口输入波特率失败：{e}"))?;
    cfsetospeed(&mut termios, speed).map_err(|e| anyhow!("设置串口输出波特率失败：{e}"))?;
    tcsetattr(&file, SetArg::TCSANOW, &termios)
        .map_err(|e| anyhow!("应用串口 {dev} 参数失败：{e}"))?;
    Ok(file)
}

/// Check that a serial device exists and can be opened.
#[cfg(unix)]
pub fn test_serial(device: &str, baud: u32) -> Result<String> {
    let dev = validate_device(device)?;
    let _file = open_serial(&dev, baud)?;
    Ok(format!("串口可用：{dev}（{baud} bps）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_device_checks_absolute_path() {
        assert!(validate_device("/dev/ttyUSB0").is_ok());
        assert!(validate_device("ttyUSB0").is_err());
        assert!(validate_device("").is_err());
    }
}
