/**
 * @file Internal library for sshweb, providing real-time communication.
 *
 * The contents of this file are technically general, not sshweb-specific, but it
 * is not open-sourced as its own library because it's not ready for that.
 */

import { Decoder, encode, type Options } from "cbor-x";

import { RECONNECT_DELAY_MS, SROCKET_BUFFER_SIZE } from "./constants";

// Rust serializes SFTP sizes and timestamps as u64. Decode CBOR int64 values
// as JavaScript numbers at the protocol boundary so UI arithmetic never mixes
// BigInt with number.
// cbor-x 1.6 supports this runtime option, but its published TypeScript
// declaration does not include it yet.
//
// `useRecords: false` is mandatory: the Decoder constructor only enables
// `mapsAsObjects` when `useRecords === false`. Without it, CBOR maps are
// decoded as Map instances and every `message.hello` / `message.shells`
// property access yields undefined - the app silently ignores all messages
// and the terminal never connects (no error is raised anywhere).
const decoderOptions = {
  int64AsNumber: true,
  useRecords: false,
  mapsAsObjects: true,
} as unknown as Options;
const decoder = new Decoder(decoderOptions);

/** Upper bound for the reconnect backoff (ms).
 *
 *  Doubling from `RECONNECT_DELAY_MS` reaches 10 s after ~5 attempts; staying
 *  there means a server that is down for a while is retried at a humane rate
 *  instead of once every 500 ms — which, from a reversed proxy or a log
 *  watcher's point of view, is a small denial of service that never stops. */
const RECONNECT_MAX_DELAY_MS = 10_000;

/** Jitter keeps a fleet of tabs (or a page restored across many tabs) from
 *  reconnecting in lockstep after a server restart. Up to 25 % of the delay,
 *  so the backoff's growth still dominates. */
const RECONNECT_JITTER_RATIO = 0.25;

/** Close codes that are **final**: retrying cannot change their outcome.
 *  `Session.svelte::onClose` turns both into an `exitReason` overlay, so
 *  reconnecting behind that overlay only produces a socket that is closed
 *  again. 4404 = the server no longer knows this session key, 4500 = the
 *  server failed while attaching. */
const FATAL_CLOSE_CODES = new Set([4404, 4500]);

export type SrocketOptions<T> = {
  /** Handle a message received from the server. */
  onMessage(message: T): void;

  /** Called when the socket connects to the server. */
  onConnect?(): void;

  /** Called when a connected socket is closed. */
  onDisconnect?(): void;

  /** Called when an incoming or existing connection is closed. */
  onClose?(event: CloseEvent): void;
};

/** True for the client messages that are worthless once they are late.
 *
 *  `data` (keystrokes) and `resize` describe the *live* terminal: replaying a
 *  backlog of them after a reconnect types a burst of stale characters into a
 *  freshly attached shell (or, worse, into whatever the shell is doing by
 *  then). Everything else — SFTP calls, `create`, `close`, `pwdRequest`, … —
 *  is an operation the caller is still waiting on, so it keeps the historical
 *  buffer-and-flush behaviour. */
function isDisposableWhileOffline(message: unknown): boolean {
  if (typeof message !== "object" || message === null) return false;
  return "data" in message || "resize" in message;
}

/** A reconnecting WebSocket client for real-time communication. */
export class Srocket<T, U> {
  #url: string;
  #options: SrocketOptions<T>;

  #ws: WebSocket | null;
  #connected: boolean;
  #buffer: Uint8Array[];
  #disposed: boolean;
  /** Pending reconnect timer (ms delay already applied). */
  #retryTimer: ReturnType<typeof setTimeout> | null;
  /** Current backoff delay, doubling per failed attempt (ms). */
  #retryDelay: number;
  /** Set by a fatal close code: reconnect for good. */
  #halted: boolean;

  constructor(url: string, options: SrocketOptions<T>) {
    this.#url = url;
    if (this.#url.startsWith("/")) {
      // Get WebSocket URL relative to the current origin.
      this.#url =
        (window.location.protocol === "https:" ? "wss://" : "ws://") +
        window.location.host +
        this.#url;
    }
    this.#options = options;

    this.#ws = null;
    this.#connected = false;
    this.#buffer = [];
    this.#disposed = false;
    this.#retryTimer = null;
    this.#retryDelay = RECONNECT_DELAY_MS;
    this.#halted = false;
    this.#reconnect();
  }

  get connected() {
    return this.#connected;
  }

  /** Queue a message to send to the server, with "at-most-once" semantics. */
  send(message: U) {
    if (this.#disposed) return;
    // Dropped before encoding: buffering then throwing the bytes away would
    // only cost CPU (see `isDisposableWhileOffline`).
    if (!this.#connected && isDisposableWhileOffline(message)) return;
    // Types in cbor-x are incorrect here, so cast to fix the error.
    // See: https://github.com/kriszyp/cbor-x/issues/120
    const data = <Uint8Array>(encode(message) as unknown);

    if (this.#connected && this.#ws) {
      this.#ws.send(data);
    } else {
      if (this.#buffer.length < SROCKET_BUFFER_SIZE) {
        this.#buffer.push(data);
      }
    }
  }

  /** Dispose of this WebSocket permanently. */
  dispose() {
    this.#stateChange(false);
    this.#disposed = true;
    this.#halted = true;
    this.#buffer = [];
    if (this.#retryTimer !== null) {
      clearTimeout(this.#retryTimer);
      this.#retryTimer = null;
    }
    if (this.#ws) {
      this.#ws.onopen = null;
      this.#ws.onclose = null;
      this.#ws.onmessage = null;
      this.#ws.close();
      this.#ws = null;
    }
  }

  #reconnect() {
    if (this.#disposed || this.#halted) return;
    if (this.#ws !== null) {
      throw new Error("invariant violation: reconnecting while connected");
    }
    this.#ws = new WebSocket(this.#url);
    this.#ws.binaryType = "arraybuffer";
    this.#ws.onopen = () => {
      // A successful connection resets the backoff: the next outage starts
      // again from the fast delay instead of inheriting an old 10 s wait.
      this.#retryDelay = RECONNECT_DELAY_MS;
      this.#stateChange(true);
    };
    this.#ws.onclose = (event) => {
      this.#options.onClose?.(event);
      this.#ws = null;
      this.#stateChange(false);
      if (FATAL_CLOSE_CODES.has(event.code)) {
        // The session itself is gone (4404) or unusable (4500). Retrying would
        // reconnect to a server that will reject it again, so stop — the
        // component has already set `exitReason` from this same event.
        this.#halted = true;
        return;
      }
      this.#scheduleReconnect();
    };
    this.#ws.onmessage = (event) => {
      if (event.data instanceof ArrayBuffer) {
        const message: T = decoder.decode(new Uint8Array(event.data));
        this.#options.onMessage(message);
      } else {
        console.warn("unexpected non-buffer message, ignoring");
      }
    };
  }

  /** Reconnect after the current backoff delay, then double it (capped).
   *
   *  Exponential rather than a fixed 500 ms: while the server is being
   *  restarted or the machine's network is down, a fixed delay hammers the
   *  server with a reconnect every half second per tab for as long as the tab
   *  stays open. */
  #scheduleReconnect() {
    if (this.#disposed || this.#halted) return;
    if (this.#retryTimer !== null) return; // already scheduled
    const base = this.#retryDelay;
    const delay = Math.min(
      RECONNECT_MAX_DELAY_MS,
      Math.round(base * (1 + Math.random() * RECONNECT_JITTER_RATIO)),
    );
    this.#retryDelay = Math.min(RECONNECT_MAX_DELAY_MS, base * 2);
    this.#retryTimer = setTimeout(() => {
      this.#retryTimer = null;
      this.#reconnect();
    }, delay);
  }

  #stateChange(connected: boolean) {
    if (!this.#disposed && connected !== this.#connected) {
      this.#connected = connected;
      if (connected) {
        this.#options.onConnect?.();

        if (!this.#ws) {
          throw new Error("invariant violation: connected but ws is null");
        }
        // Send any queued messages.
        for (const message of this.#buffer) {
          this.#ws.send(message);
        }
        this.#buffer = [];
      } else {
        this.#options.onDisconnect?.();
      }
    }
  }
}
