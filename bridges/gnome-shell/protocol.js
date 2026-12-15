// Pure NDJSON framing & strict 1 MiB line cap for GNOME Shell bridge (`TDD.md §8.3`, `R1-C3`).
// Zero GJS-only imports so this module runs directly under `node --test` in CI and local checks.

export const MAX_LINE_BYTES = 1024 * 1024;
export const READ_CHUNK_BYTES = 65536;

const UTF8_DECODER = new TextDecoder('utf-8', { fatal: true });
const UTF8_ENCODER = new TextEncoder();

export class BoundedNdjsonReader {
    constructor(maxLineBytes = MAX_LINE_BYTES) {
        this._maxLineBytes = maxLineBytes;
        this._chunks = [];
        this._bufferedBytes = 0;
    }

    reset() {
        this._chunks = [];
        this._bufferedBytes = 0;
    }

    /**
     * Ingests a `Uint8Array` read chunk and parses all complete newline-delimited JSON objects.
     * Enforces `maxLineBytes` strictly BEFORE decoding or allocating unbounded line buffers.
     *
     * @param {Uint8Array} chunk
     * @returns {{ ok: true, messages: any[] } | { ok: false, error: string }}
     */
    pushChunk(chunk) {
        if (!(chunk instanceof Uint8Array)) {
            return { ok: false, error: 'chunk must be a Uint8Array' };
        }
        if (chunk.byteLength === 0) {
            return { ok: true, messages: [] };
        }

        const messages = [];
        let start = 0;

        for (let i = 0; i < chunk.byteLength; i++) {
            if (chunk[i] === 0x0a) {
                const tailLen = i - start;
                const lineLen = this._bufferedBytes + tailLen;
                if (lineLen > this._maxLineBytes) {
                    this.reset();
                    return {
                        ok: false,
                        error: `NDJSON frame exceeds ${this._maxLineBytes} byte limit`,
                    };
                }

                const lineBytes = this._assembleLine(chunk.subarray(start, i), lineLen);
                this._chunks = [];
                this._bufferedBytes = 0;
                start = i + 1;

                // Trim optional trailing CR (`\r`)
                const trimmed =
                    lineBytes.byteLength > 0 && lineBytes[lineBytes.byteLength - 1] === 0x0d
                        ? lineBytes.subarray(0, lineBytes.byteLength - 1)
                        : lineBytes;

                if (trimmed.byteLength === 0) {
                    continue;
                }

                let text;
                try {
                    text = UTF8_DECODER.decode(trimmed);
                } catch (err) {
                    this.reset();
                    return { ok: false, error: `invalid UTF-8 in NDJSON frame: ${err.message}` };
                }

                let parsed;
                try {
                    parsed = JSON.parse(text);
                } catch (err) {
                    this.reset();
                    return { ok: false, error: `malformed JSON frame: ${err.message}` };
                }
                if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
                    this.reset();
                    return { ok: false, error: 'NDJSON frame must be a JSON object' };
                }
                messages.push(parsed);
            }
        }

        if (start < chunk.byteLength) {
            const rem = chunk.slice(start);
            if (this._bufferedBytes + rem.byteLength > this._maxLineBytes) {
                this.reset();
                return {
                    ok: false,
                    error: `buffered NDJSON line exceeds ${this._maxLineBytes} byte limit`,
                };
            }
            this._chunks.push(rem);
            this._bufferedBytes += rem.byteLength;
        }

        return { ok: true, messages };
    }

    _assembleLine(tail, totalLen) {
        if (this._chunks.length === 0) {
            return tail;
        }
        const out = new Uint8Array(totalLen);
        let offset = 0;
        for (const c of this._chunks) {
            out.set(c, offset);
            offset += c.byteLength;
        }
        out.set(tail, offset);
        return out;
    }
}

/**
 * Serializes a JS object into a bounded NDJSON `Uint8Array` line (`<= MAX_LINE_BYTES`).
 *
 * @param {object} obj
 * @param {number} [maxLineBytes]
 * @returns {Uint8Array}
 */
export function encodeNdjsonLine(obj, maxLineBytes = MAX_LINE_BYTES) {
    const encoded = UTF8_ENCODER.encode(`${JSON.stringify(obj)}\n`);
    if (encoded.byteLength > maxLineBytes) {
        throw new Error(`outbound NDJSON frame exceeds ${maxLineBytes} bytes`);
    }
    return encoded;
}
