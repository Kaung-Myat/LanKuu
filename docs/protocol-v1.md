# LanKuu wire protocol v4

LanKuu v4 uses one TCP connection per payload. Multi-byte integers are unsigned
and encoded in network byte order (big endian). File bytes are streamed and are
never wrapped in JSON or Base64.

Default ports:

- TCP `45454` for transfers
- UDP `45455` for discovery

## Transfer frame

| Field | Size | Value |
|---|---:|---|
| Magic | 8 bytes | ASCII `LANKUU04` |
| Client ephemeral key | 32 bytes | X25519 public key |
| Server ephemeral key | 32 bytes | X25519 public key |
| Server authenticator | 32 bytes | HMAC-SHA256 over the handshake transcript |
| Nonce prefix | 8 bytes | Random per transfer |
| Encrypted metadata frame | variable | AES-256-GCM ciphertext, length-prefixed with `u32` |
| Encrypted payload frames | variable | 256 KiB plaintext chunks, each length-prefixed with `u32` |

The QR pairing secret authenticates the ephemeral handshake. Both peers derive
a per-connection AES-256 key from X25519 using HKDF-SHA256; ephemeral private
keys are discarded after the handshake, providing forward secrecy.

Metadata plaintext before encryption is `kind` (1 byte), name length (`u16`),
payload length (`u64`), and UTF-8 name. The AES-256 key is SHA-256 of the QR
pairing secret; the secret itself is never sent. Frame nonce is the prefix
followed by a big-endian `u32` counter: metadata uses counter 0, then chunks
use counters 1 onward. `LANKUU04` is authenticated additional data.

After consuming exactly the declared payload length, the receiver returns an
encrypted `OK` acknowledgment using the next counter.

- `OK` — the payload was committed successfully
- `ER` — the payload was rejected or failed

The sender half-closes its write side after the payload and waits for the
acknowledgment. A receiver must treat an early EOF as a failed transfer and must
not publish a partial file.

### Multi-file batches

A multi-file selection is sent as an ordered sequence of independent v4 file
transfers. The sender waits for the `OK` or `ER` acknowledgment for the current
file before opening the next connection. A failed file does not cancel the
remaining selection, so the sender can report complete, partial, and failed
batch results without changing the wire format.

Text payloads are UTF-8 and limited to 16 MiB. Receivers must discard directory
components and control characters from incoming file names.

## Discovery

A searching device broadcasts this exact UDP datagram to port `45455`:

```text
LANKUU_DISCOVER_V1
```

An active receiver responds by unicast to the source address and port:

```text
LANKUU_HERE_V1|<device-name>|<tcp-port>
```

The device name must replace `|` with `_`.

## Compatibility policy

The eight-byte magic includes the major wire version. Incompatible protocol
changes use a new magic value. Implementations must reject unknown magic and
payload kinds instead of guessing.

## Security status

Version 4 rejects an unauthenticated peer before its text or file payload is read.
AES-256-GCM encrypts and authenticates metadata and every payload chunk. Each
transfer has a random nonce prefix and monotonically increasing frame counter.
