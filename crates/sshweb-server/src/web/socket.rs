use std::sync::Arc;

use anyhow::Result;
use axum::extract::{
    ws::{Message, WebSocket, WebSocketUpgrade},
    Path, State,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tracing::{error, info_span, warn, Instrument};

use crate::session::Session;
use crate::web::protocol::{WsClient, WsServer};
use crate::ServerState;

/// Cap on a single inbound WebSocket message (安全审查 M4). Chunked uploads
/// send 4 MiB slices (`UPLOAD_CHUNK`); editor saves can be a few MB. 16 MiB
/// bounds a malicious client from pushing multi-hundred-MB frames into the
/// write queue.
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// How many SFTP / history / suggest operations may run at once **per
/// session**. They are spawned off the message loop, but nothing else bounds
/// them: a client (or a held-down key in the path box) could otherwise create
/// unbounded tasks that all queue on the same SFTP pool. The limit is well
/// above what the UI produces in normal use (the frontend debounces path
/// completion and keeps one upload chunk in flight per file).
///
/// The UI must therefore **not** fan a user action out into one message per
/// item: a nine-row selection sent as nine `sftpRemove`s had the extras
/// refused here, which surfaced as 「删除失败：操作过多，请稍后再试」 on a
/// plain multi-select delete (已知坑 123). Bulk actions are single messages
/// that do their own bounded looping server-side (`SftpRemoveMany`).
pub(crate) const MAX_CONCURRENT_OPS: usize = 8;

pub async fn get_session_ws(
    Path(name): Path<String>,
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    // Block Cross-Site WebSocket Hijacking (CSWSH) from other localhost ports,
    // sibling subdomains, or cross-site pages before checking cookies or
    // touching the session table.
    if let Some(resp) = super::verify_same_origin(&headers, state.config().secure_cookies()) {
        return resp;
    }

    // The browser sends the same-origin HttpOnly cookie during the WebSocket
    // upgrade. Reject unauthenticated upgrades before creating a session.
    if let Some(resp) = super::require_auth(&state, &headers) {
        return resp;
    }

    // Create or resume the session **before** the upgrade completes.
    //
    // The path segment is the stable session key: a live session is reused (a
    // browser refresh reconnects to the same terminal processes), otherwise one
    // is created and its initial shell spawned. Doing this ahead of
    // `on_upgrade` is what makes the anti-abuse session ceiling an honest HTTP
    // response (`state::MAX_SESSIONS`): once the socket has been upgraded there
    // is no way to send a 503, so a refusal inside the upgrade closure could
    // only be a dropped connection the browser reports generically.
    //
    // The check and the insert are atomic in `get_or_try_create`, and an
    // **existing** name is always resumed — a full table never locks anyone out
    // of the terminals they already have open. A session whose upgrade then
    // fails is simply idle with no client and is reaped by the usual idle TTL
    // (`Session::new` starts `idle_since` at creation for exactly that case).
    let session = match state.get_or_try_create(&name, || {
        let session = Session::new(name.clone(), state.shell_command(), state.config());
        if let Err(err) = session.create_shell(0, 0, None, None, String::new()) {
            warn!(?err, "failed to spawn initial shell");
        }
        session
    }) {
        Ok(session) => session,
        Err(limit) => {
            warn!(session = %name, "refusing to create a new session: table is full");
            return super::error_response(StatusCode::SERVICE_UNAVAILABLE, limit.to_string());
        }
    };

    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            let span = info_span!("ws");
            async move {
                // Attach **inside** the upgraded socket, never before it: a
                // failed/cancelled upgrade must not leave the session with a
                // client that never disconnects, or it would never be idle and
                // never be reclaimed.
                let (sub_id, mut output_rx) = session.attach();

                if let Err(err) = handle_socket(socket, &session, &mut output_rx).await {
                    warn!(?err, "websocket exiting early");
                }

                // Disconnect must NOT destroy the session: its terminal
                // processes keep running (with output buffered) so a refresh
                // can reattach. Idle sessions are reclaimed later by
                // ServerState::reclaim_idle.
                session.detach(sub_id);
            }
            .instrument(span)
        })
}

/// Serialize a server message into a binary WebSocket message.
fn encode(msg: WsServer) -> Result<Message> {
    let mut buf = Vec::new();
    ciborium::ser::into_writer(&msg, &mut buf)?;
    Ok(Message::Binary(Bytes::from(buf)))
}

/// Receive a message from the client over WebSocket.
///
/// A payload that cannot be decoded is logged and **skipped**, not propagated:
/// returning the error would tear down the whole connection, which is far worse
/// than losing one message. A single dropped chunk is retried by the client's
/// upload watchdog; a dropped connection aborts every in-flight operation on
/// that session (已知坑 100 was exactly this: one rejected `sftpWriteAt` at the
/// 4 GiB boundary killed the socket and stalled the upload).
async fn recv(
    stream: &mut (impl StreamExt<Item = Result<Message, axum::Error>> + Unpin),
) -> Result<Option<WsClient>> {
    Ok(loop {
        match stream.next().await.transpose()? {
            Some(Message::Text(_)) => warn!("ignoring text message over WebSocket"),
            Some(Message::Binary(msg)) => match ciborium::de::from_reader::<WsClient, _>(&*msg) {
                Ok(client) => break Some(client),
                Err(err) => {
                    // Never log raw frame bytes: malformed auth/server frames
                    // could carry credentials near the start of the payload.
                    warn!(
                        len = msg.len(),
                        %err,
                        "dropping undecodable client message"
                    );
                }
            },
            Some(_) => (), // ignore other message types, keep looping
            None => break None,
        }
    })
}

/// Handle an incoming live WebSocket connection to a given session.
///
/// The send side is driven by a dedicated writer task fed through a channel,
/// so a slow / large outgoing message (e.g. a huge SFTP listing or a burst of
/// terminal chunks) never blocks the receive loop. Otherwise the whole session
/// freezes: one blocked `socket.send` prevents the loop from reading the
/// client's next message, and every operation appears stuck.
async fn handle_socket(
    socket: WebSocket,
    session: &Arc<Session>,
    output_rx: &mut mpsc::Receiver<WsServer>,
) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<WsServer>(512);

    // Writer task: drains the outbound queue into the socket. It does not
    // await on anything else, so backpressure from a slow client only blocks
    // this task, never the message-processing loop.
    let writer = tokio::spawn(async move {
        let mut result: Result<()> = Ok(());
        while let Some(msg) = out_rx.recv().await {
            match encode(msg) {
                Ok(m) => {
                    if let Err(err) = sink.send(m).await {
                        result = Err(err.into());
                        break;
                    }
                }
                Err(err) => {
                    result = Err(err);
                    break;
                }
            }
        }
        result
    });

    let session_owned = Arc::clone(session);

    let loop_result: Result<()> = async {
        loop {
            tokio::select! {
                _ = session_owned.terminated() => break Ok(()),
                Some(msg) = output_rx.recv() => {
                    let _ = out_tx.try_send(msg);
                }
                result = recv(&mut stream) => {
                    match result? {
                        Some(msg) => dispatch(&session_owned, msg, &out_tx),
                        None => break Ok(()),
                    }
                }
            }
        }
    }
    .await;

    // Signal the writer to stop and wait for it to flush/close.
    drop(out_tx);
    writer.await??;
    loop_result?;
    Ok(())
}

/// Clone the session into a background task created by `create`, reporting any
/// error through the session's bounded output queue. All slow SFTP operations
/// run this way so the message loop never awaits on network/file I/O.
///
/// The number of concurrently running operations **per session** is bounded by
/// [`MAX_CONCURRENT_OPS`]: an authenticated client can send SFTP messages far
/// faster than they complete (a held-down key in the path box emits a
/// `sftpSuggest` every 150 ms, a scripted client much faster), and every one of
/// them would otherwise become a task holding a path and a buffer while
/// queueing on the same pool. Past the cap the request is refused through the
/// normal error channel instead of piling up.
fn spawn_op<F, Fut>(session: &Arc<Session>, label: &'static str, create: F)
where
    F: FnOnce(Arc<Session>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let permits = Arc::clone(&session.ops);
    let Ok(permit) = permits.try_acquire_owned() else {
        session.error(format!("{label}：操作过多，请稍后再试"));
        return;
    };
    let session = Arc::clone(session);
    tokio::spawn(async move {
        // Held until the operation finishes, so the cap counts *running*
        // operations rather than queued tasks.
        let _permit = permit;
        if let Err(e) = create(Arc::clone(&session)).await {
            session.error(format!("{label}：{err:#}", err = e));
        }
    });
}

/// Dispatch a single client message. All slow operations are spawned onto
/// separate tasks; nothing here awaits on network/file I/O. Errors use the
/// same bounded output queue as other server messages.
///
/// `pong_tx` is the **per-connection** direct channel (see `handle_socket`).
/// The `Pong` reply must not go through [`Session::send`], which clones one
/// message into *every* attached subscriber: with two tabs of the same session
/// open, each page then receives the other page's pongs as well, pairs them
/// with its own older stamps and reports a round trip inflated by a multiple of
/// the 1 s probe interval (the classic symptom is "≈2000 ms but the terminal
/// feels fine"). Measured directly: one `ping` produced a `pong` on both
/// sockets.
fn dispatch(session: &Arc<Session>, msg: WsClient, pong_tx: &mpsc::Sender<WsServer>) {
    match msg {
        WsClient::Create(x, y, server, cwd, label) => {
            if let Err(e) = session.create_shell(x, y, server, cwd, label.unwrap_or_default()) {
                session.error(e.to_string());
            }
        }
        WsClient::CreateContainer(host_sid, container, label) => {
            if let Err(e) =
                session.create_container_shell(host_sid, container, label.unwrap_or_default())
            {
                session.error(e.to_string());
            }
        }
        WsClient::CreateContainerInDir(sid, cwd) => {
            if let Err(e) = session.create_container_shell_in_dir(sid, cwd) {
                session.error(e.to_string());
            }
        }
        WsClient::ContainerSftpOpen(host_sid, container) => {
            let sid = match session.connect_container_sftp_shell(host_sid, container) {
                Ok(sid) => sid,
                Err(err) => {
                    session.error(err.to_string());
                    return;
                }
            };
            spawn_op(session, "容器 SFTP 探测", move |s| async move {
                s.sftp_probe(sid).await;
                Ok(())
            });
        }
        WsClient::SftpConnect(mut server) => {
            // Resolve key-mode auth before storing the headless shell, so the
            // pool shares a config that already carries the private key.
            if let Err(e) = session.resolve_auth(&mut server) {
                session.error(e.to_string());
                return;
            }
            let sid = match session.connect_sftp_shell(server) {
                Ok(sid) => sid,
                Err(err) => {
                    session.error(err.to_string());
                    return;
                }
            };
            // Probe the initial directory and effective user off the socket
            // loop. The probe runs on the same SSH connection the SFTP pool
            // will reuse, so the first listing needs no second handshake.
            spawn_op(session, "SFTP 探测", move |s| async move {
                s.sftp_probe(sid).await;
                Ok(())
            });
        }
        WsClient::SftpOpen(id) => {
            spawn_op(session, "SFTP 打开", move |s| async move {
                s.sftp_open(id).await;
                Ok(())
            });
        }
        WsClient::SetActive(id) => {
            session.set_active(id);
        }
        WsClient::ReorderShells(ids) => {
            if let Err(e) = session.reorder_shells(ids) {
                session.error(e.to_string());
            }
        }
        WsClient::Close(id) => {
            if let Err(e) = session.close_shell(id) {
                session.error(e.to_string());
            }
        }
        WsClient::Resize(id, winsize) => {
            if let Err(err) = session.resize_shell(id, winsize) {
                error!(%id, ?err, "failed to resize shell");
                session.error(err.to_string());
            }
        }
        WsClient::Data(id, data) => {
            session.send_input(id, data.to_vec());
        }
        WsClient::PwdRequest(id) => {
            spawn_op(session, "获取工作目录失败", move |s| async move {
                s.pwd_request(id).await;
                Ok(())
            });
        }
        WsClient::CommandHistoryRequest(id) => {
            // Reads the shell's history file (local: `std::fs` off-thread;
            // remote: SFTP) — a network/disk operation, so it must not run in
            // the message loop (坑 12). The reply carries its own `notice`
            // instead of an `error`, so the sidebar always gets an answer.
            spawn_op(session, "读取历史命令失败", move |s| async move {
                s.command_history(id).await;
                Ok(())
            });
        }
        WsClient::SftpSuggest(id, path, prefix) => {
            // Path-bar autocomplete: same rule as every other SFTP branch — it
            // touches the filesystem (remote: the network), so it must be
            // spawned. It never reports an error: a missing/half-typed
            // directory simply yields no suggestions.
            spawn_op(session, "路径补全失败", move |s| async move {
                s.sftp_suggest(id, path, prefix).await;
                Ok(())
            });
        }
        WsClient::Ping(stamp) => {
            // Echo the browser's own clock reading: the RTT is measured on the
            // side that can time it. No awaits, no allocation beyond the
            // message — this arm must stay as cheap as it is, or the number it
            // produces measures the server rather than the link.
            //
            // Reply on **this socket only** (`pong_tx`, not
            // `Session::send` — see the doc above).
            let _ = pong_tx.try_send(WsServer::Pong(stamp));
        }
        WsClient::SftpList(id, path) => {
            spawn_op(session, "列表失败", move |s| async move {
                s.sftp_list(id, path).await?;
                Ok(())
            });
        }
        WsClient::SftpRead(id, path) => {
            spawn_op(session, "读取失败", move |s| async move {
                s.sftp_read(id, path).await?;
                Ok(())
            });
        }
        WsClient::SftpWriteAt(id, path, offset, data) => {
            // Ordered queue: applies chunks sequentially, never blocks the
            // loop.
            session.enqueue_write_at(id, path, offset, data);
        }
        WsClient::SftpWrite(id, path, data) => {
            // Whole-file saves share the FIFO write queue with chunked
            // uploads, so save-vs-upload ordering is preserved.
            session.enqueue_write(id, path, data);
        }
        WsClient::SftpUploadDone(id, path, total) => {
            // Queue the size check after every chunk of this path, so the
            // verification cannot run while a chunk is still being written.
            session.enqueue_upload_done(id, path, total);
        }
        WsClient::SftpUploadAbort(id, path) => {
            // Deleting a partial upload goes through the same queue: a chunk
            // still queued for this path would otherwise be written *after*
            // the delete, resurrecting the partial file.
            session.enqueue_upload_abort(id, path);
        }
        WsClient::SftpMkdir(id, path) => {
            spawn_op(session, "创建目录失败", move |s| async move {
                s.sftp_mkdir(id, path).await?;
                Ok(())
            });
        }
        WsClient::SftpRemove(id, path, is_dir) => {
            spawn_op(session, "删除失败", move |s| async move {
                s.sftp_remove(id, path, is_dir).await?;
                Ok(())
            });
        }
        WsClient::SftpRemoveMany(id, paths) => {
            // **One** spawned operation for the whole batch: the per-session
            // permit cap (`MAX_CONCURRENT_OPS`) is what the file manager used
            // to hit when it sent one `sftpRemove` per selected row — past
            // eight rows the rest were refused with 操作过多 (已知坑 123).
            // Batching keeps the resource bound (one permit, one pool
            // connection) without capping how many files a user may delete.
            spawn_op(session, "删除失败", move |s| async move {
                s.sftp_remove_many(id, paths).await;
                Ok(())
            });
        }
        WsClient::SftpRename(id, from, to) => {
            spawn_op(session, "重命名失败", move |s| async move {
                s.sftp_rename(id, from, to).await?;
                Ok(())
            });
        }
        WsClient::SftpRenameMany(id, pairs) => {
            spawn_op(session, "移动失败", move |s| async move {
                s.sftp_rename_many(id, pairs).await;
                Ok(())
            });
        }
        WsClient::SftpCopy(id, from, to) => {
            spawn_op(session, "复制失败", move |s| async move {
                s.sftp_copy(id, from, to).await?;
                Ok(())
            });
        }
        WsClient::SftpCopyMany(id, pairs) => {
            spawn_op(session, "复制失败", move |s| async move {
                s.sftp_copy_many(id, pairs).await;
                Ok(())
            });
        }
        WsClient::SftpProps(id, req_id, paths) => {
            spawn_op(session, "获取属性失败", move |s| async move {
                s.sftp_props(id, req_id, paths).await?;
                Ok(())
            });
        }
        WsClient::SftpChmod(id, path, mode, recursive) => {
            spawn_op(session, "修改权限失败", move |s| async move {
                s.sftp_chmod(id, path, mode, recursive).await?;
                Ok(())
            });
        }
        WsClient::SftpTail(id, req_id, path, max_bytes) => {
            spawn_op(session, "读取尾部失败", move |s| async move {
                s.sftp_tail(id, req_id, path, max_bytes).await?;
                Ok(())
            });
        }
        WsClient::SftpSearch(id, req_id, root, query, content_mode, regex_mode) => {
            spawn_op(session, "搜索失败", move |s| async move {
                s.sftp_search(id, req_id, root, query, content_mode, regex_mode)
                    .await?;
                Ok(())
            });
        }
    }
}
