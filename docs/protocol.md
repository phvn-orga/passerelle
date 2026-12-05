# Protocol

One TCP connection, opened by the Linux agent to the Windows agent (port 47210 by default), inside
the Nebula network. Nebula encrypts and authenticates: the protocol adds neither encryption nor
authentication. It is implemented once, in the `passerelle-proto` crate, used by both agents. This
document is its specification; in case of a discrepancy, it prevails and the code is fixed.

## Frames

```
┌────────────────────┬──────────┬───────────────────────┐
│ length: u32 BE     │ type: u8 │ payload (length - 1)  │
└────────────────────┴──────────┴───────────────────────┘
```

- `length` counts the type and the payload, not itself.
- **Maximum length: 21 MiB** (20 MiB of content plus the header margin). A longer frame, an unknown
  type or an unreadable payload closes the connection: neither side tries to guess.
- Control payloads are JSON (UTF-8). Content payloads (clipboard, audio) are binary.

## Messages

| Type | Name | Direction | Payload |
|---|---|---|---|
| `0x01` | `Hello` | both, first | JSON `{ "version": 1, "role": "linux" \| "windows", "name": "<host>" }` |
| `0x02` | `Ping` | both | empty |
| `0x03` | `Pong` | both | empty |
| `0x10` | `MicDemand` | W → L | JSON `{ "active": bool, "process": "<name>" \| null }` |
| `0x11` | `MicAudio` | L → W | PCM s16le, 48 kHz, mono: one 20 ms frame = 960 samples = 1920 bytes |
| `0x12` | `MicStop` | L → W | empty |
| `0x20` | `ClipboardData` | L → W, and W → L in answer to `ClipboardPull` | 1 kind byte (`0x01` UTF-8 text with LF, `0x02` PNG), then the content |
| `0x21` | `ClipboardPull` | L → W | empty |
| `0x22` | `ClipboardUnchanged` | W → L, in answer to `ClipboardPull` | empty |

## Sequence

1. **Opening.** Each side sends `Hello` then waits for the other's, with a 5 s timeout. A different
   `version`, a `role` that is not the expected one, or (Linux side) a `name` different from
  `peer_name` (compared case-insensitively) closes the connection with a clear message in the log.
2. **Liveness.** `Ping` every 5 s if nothing else went through; without any byte received for 15 s,
   the connection is considered dead and closed. The timeout counts bytes, not complete frames:
   a 20 MiB content over slow Wi-Fi can take more than 15 s to go through.
3. **Clipboard to Windows.** `ClipboardData` sent by Linux, without an answer. Windows sets it and
   notes its clipboard sequence number.
4. **Clipboard to Linux.** Linux sends `ClipboardPull`. Windows answers `ClipboardData` if its
   clipboard has changed since the last content set and it contains text or an image not
   marked as secret, otherwise `ClipboardUnchanged`. Linux waits for the answer 5 s at most; past this
   delay, it closes the connection and reconnects, so that a late answer does not become an
   unsolicited `ClipboardData`. An answer that arrives when Moonlight has regained the focus is
   ignored: the Linux clipboard stays as it is. The same goes for the answer to a request sent
   before Linux sent content: Windows read its clipboard before receiving that content, which is
   newer.
5. **Microphone.** Windows sends `MicDemand` on each state change, and once right after `Hello`.
   Linux sends `MicAudio` frames as long as it is allowed to, then `MicStop`.

## Reception rules

- Linux **accepts `ClipboardData` only if it has a pending `ClipboardPull`.** An unsolicited
  `ClipboardData` frame closes the connection.
- Windows never sends `ClipboardData` on its own.
- `MicAudio` received without an active `MicDemand` on the Windows side is ignored (the demand may
  have just dropped); it is not an error.
- An image received by Linux is decoded then re-encoded as PNG before being set; a decoding failure
  makes the content ignored, without closing the connection.

## Evolution

Every change increments `version`. Both agents are updated together (same releases),
so no compatibility between versions is maintained: a different version refuses the connection
and says so.
