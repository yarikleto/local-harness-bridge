// Large enough for captured records, >1 MiB multibyte tool output, and a 1 MiB prompt echoed as JSON.
export const DEFAULT_MAX_RECORD_BYTES = 4 * 1024 * 1024;

/** Internal byte-bounded UTF-8 line framing, with readline's LF, CRLF, CR and final-tail behavior. */
export class RecordFramer {
  #parts: Buffer[] = [];
  #bytes = 0;
  #afterCR = false;
  #failed = false;

  readonly limit: number;
  readonly onLine: (line: string) => void;
  readonly onError: (error: Error) => void;
  constructor(limit: number, onLine: (line: string) => void, onError: (error: Error) => void) {
    this.limit = Number.isSafeInteger(limit) && limit > 0 ? limit : DEFAULT_MAX_RECORD_BYTES;
    this.onLine = onLine;
    this.onError = onError;
  }

  write(chunk: Buffer): void {
    if (this.#failed) return;
    let start = 0;
    for (let index = 0; index < chunk.length; index++) {
      const byte = chunk[index];
      if (this.#afterCR) {
        this.#afterCR = false;
        if (byte === 10) {
          start = index + 1;
          continue;
        }
      }
      if (byte !== 10 && byte !== 13) continue;
      if (!this.#append(chunk.subarray(start, index))) return;
      this.#emit();
      this.#afterCR = byte === 13;
      start = index + 1;
    }
    this.#append(chunk.subarray(start));
  }

  end(): void {
    if (!this.#failed && this.#bytes > 0) this.#emit();
  }

  #append(part: Buffer): boolean {
    if (part.length > this.limit - this.#bytes) {
      this.#failed = true;
      this.#parts = [];
      this.#bytes = 0;
      this.onError(new Error(`protocol record exceeded maxRecordBytes (${this.limit} UTF-8 bytes)`));
      return false;
    }
    if (part.length) {
      this.#parts.push(Buffer.from(part));
      this.#bytes += part.length;
    }
    return true;
  }

  #emit(): void {
    const line = Buffer.concat(this.#parts, this.#bytes).toString('utf8');
    this.#parts = [];
    this.#bytes = 0;
    if (line.trim() !== '') this.onLine(line);
  }
}
