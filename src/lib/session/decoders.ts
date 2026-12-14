/** Per-shell streaming UTF-8 decoders.
 *
 *  A `chunks` payload is an arbitrary slice of a shell's byte stream, so a
 *  multi-byte character (CJK, emoji) is routinely split across two chunks.
 *  Each shell keeps its own streaming `TextDecoder` so chunk boundaries stay
 *  intact and shells never splice half-characters into each other (known
 *  pitfall 85 on the server side is the same persistence rule). */
export function createShellDecoders() {
  const decoders = new Map<number, TextDecoder>();

  function get(shellId: number): TextDecoder {
    let decoder = decoders.get(shellId);
    if (!decoder) {
      decoder = new TextDecoder();
      decoders.set(shellId, decoder);
    }
    return decoder;
  }

  /** Flush a shell's decoder and drop it (shell closed / connection lost). */
  function release(shellId: number): void {
    const decoder = decoders.get(shellId);
    if (!decoder) return;
    decoder.decode();
    decoders.delete(shellId);
  }

  function releaseAll(): void {
    for (const shellId of [...decoders.keys()]) release(shellId);
  }

  return {
    decode(shellId: number, bytes: Uint8Array): string {
      return get(shellId).decode(bytes, { stream: true });
    },
    release,
    releaseAll,
  };
}
