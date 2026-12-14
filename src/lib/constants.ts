/** Cross-cutting numeric constants shared across the frontend.
 *
 *  Keeping these in one module prevents the same literal (e.g. `5000`) being
 *  reused with different meanings in unrelated places and drifting from its
 *  i18n copy.
 */

/** Max terminal tabs per session (mirrored by the `session.limit` i18n text,
 *  which interpolates this value via `{n}`). */
export const MAX_TERMINALS = 14;

/** Auth-state probe throttle after a WebSocket disconnect (ms). */
export const AUTH_PROBE_THROTTLE_MS = 5000;

/** Default terminal scrollback lines. */
export const DEFAULT_SCROLLBACK = 5000;

/** Upper bound for the scrollback setting; `settings.ts` clamps to it.
 *
 *  The value is applied to xterm's `scrollback`, which keeps that many lines
 *  per terminal in the browser's memory, so an unbounded (hand-edited or
 *  pasted) number would slowly eat the tab's heap. 100k lines is ~4x the
 *  default and already far beyond what any terminal is scrolled back on
 *  purpose. */
export const SCROLLBACK_MAX = 100000;

/** Terminal font size (px) and the range the settings UI accepts.
 *
 *  xterm requires a positive size, and the character cell is measured from it,
 *  so the range also bounds how much of the pane a single row can take. The
 *  default is the value the terminal shipped with before the setting existed,
 *  so an existing user sees no change until they touch it. */
export const DEFAULT_FONT_SIZE = 14;
export const FONT_SIZE_MIN = 8;
export const FONT_SIZE_MAX = 32;

/** Max file-list rows rendered at once (larger directories are searchable). */
export const MAX_FILE_ROWS = 2000;

/** Cap for multi-item archive filenames (chars, keeps at least one name). */
export const ARCHIVE_NAME_CAP = 40;

/** Custom file-tooltip hover delay (ms). */
export const TOOLTIP_DELAY_MS = 500;

/** Server-stats polling interval (ms). */
export const STATS_POLL_MS = 1000;

/** Link-quality probe interval (ms). One second, matching the server-side SSH
 *  ping cadence: the nav-bar light then reacts to a degrading link within a
 *  couple of seconds (the consumer smooths the samples, so a faster timer would
 *  only add noise). */
export const LATENCY_PING_MS = 1000;

/** WebSocket reconnect delay after a disconnect (ms). */
export const RECONNECT_DELAY_MS = 500;

/** Number of messages to queue while the WebSocket is disconnected. */
export const SROCKET_BUFFER_SIZE = 64;

/** Chunk size for chunked SFTP uploads (bytes, see `sftpWriteAt`).
 *
 *  A chunk has to travel browser → server and be written before its ack comes
 *  back, so the old one-chunk-at-a-time pacing made throughput
 *  `chunk / round trip` — a small chunk makes it latency-bound. Over a jump
 *  host (~20 ms RTT) 240 KiB measured 2.9 MiB/s and 4 MiB measured 7.0 MiB/s
 *  (with the server pipelining the pieces internally, more). The SFTP request
 *  size is unaffected: the server still splits a chunk into the server's
 *  advertised per-request limit.
 *
 *  Kept well under the server's 16 MiB WebSocket message cap, and small enough
 *  that a retry after a watchdog timeout does not re-send much. */
export const UPLOAD_CHUNK = 4 * 1024 * 1024;

/** How many chunks may be in flight at once.
 *
 *  Latency is the reason this is not 1: an ack-gated upload moves
 *  `chunk / RTT` bytes per second, so on a 20 ms link 4 MiB chunks cap out
 *  around 190 MiB/s *only* if the round trip is the only cost — in practice
 *  the server's disk write and the browser's `FileReader` sit inside that
 *  window too, and the measured result was about half of plain `scp`.
 *  Three chunks keep the pipe busy across one round trip (~12 MiB of
 *  in-browser memory) without flooding the server's bounded write queue
 *  (`WRITE_QUEUE_CAP`). Reordering is not a concern: the server applies the
 *  chunks through one FIFO worker, so arrival order — which is send order —
 *  is preserved, and the offset-0 truncate still runs first. */
export const UPLOAD_MAX_INFLIGHT = 3;

/** Upload chunk-ack watchdog: if a chunk isn't acknowledged within this long
 *  (ms), it is retried — a dropped `sftpWriteOk` (the server's 512-bounded
 *  output queue is best-effort) must not stall an upload forever. Longer than
 *  the server's 30s SFTP-op timeout so a legitimate slow write is not retried
 *  prematurely. */
export const UPLOAD_ACK_TIMEOUT_MS = 60_000;

/** Consecutive watchdog timeouts before an upload is marked failed. */
export const UPLOAD_MAX_RETRIES = 3;

/** sessionStorage key for the upload task list: survives a browser refresh so
 *  the transfer-panel button and finished/interrupted records stay visible
 *  until the user clears them. */
export const UPLOAD_TASKS_KEY = "sshweb-upload-tasks";

/** Default SSH port when a server form omits it. */
export const DEFAULT_SSH_PORT = 22;

/** Default SOCKS5 proxy port when a proxy form omits it. */
export const DEFAULT_SOCKS_PORT = 1080;

/** localStorage keys (legacy migration + client-side preferences). */
export const STORAGE_KEY_SERVERS = "sshx-servers-store";
export const STORAGE_KEY_LANGUAGE = "sshweb-language";
export const STORAGE_KEY_SETTINGS = "sshweb-settings-store";

/** sessionStorage key for the stable session id: reconnecting to the same
 *  key after a browser refresh reattaches to the live server-side session
 *  (terminals/processes are preserved). */
export const SESSION_STORAGE_KEY = "sshweb-session-key";

/** sessionStorage keys for editor-tab / unsaved-draft persistence across a
 *  refresh (drafts prevent losing unsaved edits on reload). */
export const EDITORS_STATE_KEY = "sshweb-editors-state";
export const EDITOR_DRAFTS_KEY = "sshweb-editor-drafts";

/** Editor drafts are skipped above this size (bytes) to keep the
 *  sessionStorage budget sane. */
export const EDITOR_DRAFT_MAX_BYTES = 1 << 20;

/** Unsaved editor drafts are discarded after this long without any edit
 *  (ms). Stale drafts could otherwise be overlaid onto a file that changed a
 *  lot on disk since. */
export const EDITOR_DRAFT_TTL_MS = 7 * 24 * 60 * 60 * 1000; // 7 days

/** Coalescing interval for writing the editor draft table to sessionStorage
 *  (ms). A session may hold several drafts of up to `EDITOR_DRAFT_MAX_BYTES`
 *  each, so re-serializing the whole table on every typing debounce is
 *  wasteful; the table is kept in memory and written at most once per
 *  interval, plus forcibly on `pagehide`/`beforeunload`. */
export const EDITOR_DRAFT_PERSIST_MS = 1000;

/** Minimum interval between upload-task-list writes to sessionStorage (ms).
 *  Every acknowledged chunk updates one task's progress, and a large upload has
 *  thousands of chunks: the store is updated immediately (the panel must stay
 *  live), only the storage write is coalesced. Task exit (done/error/cancel)
 *  and page unload write immediately. */
export const UPLOAD_TASKS_PERSIST_MS = 200;

/** sessionStorage key for the file-manager view (browsed shell + path),
 *  restored after a refresh. */
export const SFTP_VIEW_STORAGE_KEY = "sshweb-sftp-view";

/** sessionStorage key for which side panel is open ("servers" | "files" |
 *  "snippets" | null), restored after a refresh. */
export const PANEL_STORAGE_KEY = "sshweb-panel";

/** Max length (chars) of a saved command snippet, mirrored by the server's
 *  `MAX_SNIPPET_CHARS` (`config.rs`). Longer input is rejected in the dialog
 *  rather than silently truncated. */
export const MAX_SNIPPET_CHARS = 8000;

/** Line threshold above which the file editor switches to light (no-highlight,
 *  no-diff, no-search) mode (已知坑 5 / 113). Kept here instead of
 *  `editor/languages.ts` so `Editor.svelte` does not pull the language registry
 *  into the main bundle. */
export const LIGHT_MODE_LINE_LIMIT = 5000;
