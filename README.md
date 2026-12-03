# rphone

Console SIP softphone in Rust: [rvoip](https://github.com/eisenzopf/rvoip) for SIP/RTP,
PulseAudio for audio, ratatui for the UI.

    cargo run --release                # uses ~/.config/rphone/config.toml
    rphone --list-devices              # PulseAudio indices/names for capture-dev / playback-dev
    rphone --account work              # start on a different account
    rphone --log-file /tmp/rphone.log  # rvoip debug log (RUST_LOG filters it)

At startup rphone registers the account that was last registered successfully
(remembered as `last_account` in `recent.toml`), or the first account if there is none
or it no longer exists. `--account` overrides this.

See `config.example.toml` for every key.

## Keys

| Where    | Key | Action |
|----------|-----|--------|
| anywhere | Tab / Shift-Tab | move focus: Accounts → Dialpad → Recent → SIP messages → Events |
| anywhere | F3 / F4 / F5 / F9 | answer-or-call / hang up / redial last number / mute |
| anywhere | Ctrl-Q, F10 | quit (hangs up and deregisters first) |
| anywhere | Ctrl-C | exit immediately, no hang-up or deregistration |
| Accounts | ↑↓ Enter | pick an account; deregisters the old one and registers it |
| Dialpad, idle | digits, `*#+`, letters/`@` for URIs; Enter; Esc; ⌫ | edit number, call, clear |
| Dialpad, ringing | Enter / Esc | answer / reject (603) |
| Dialpad, in call | `0-9 * # A-D` / `m` / Esc | send DTMF / mute / hang up |

During a call the dialpad shows a live link, `☎️ ███▌····|···▐████ 🏢`. It is two level meters that meet in the middle:

- **Green:** your voice level, growing rightward from ☎️.
- **Cyan:** the far end's level, growing leftward from 🏢.

When both sides are at full volume the meters join into one solid bar. If one side's audio stops arriving, its half of the dots turns red, which means one-way audio. The green meter stays empty while muted. Each DTMF digit, once sent, travels across the wire in amber.
| Recent | ↑↓ / Enter / Space or e / Del or d | select / call it / copy to dialpad / remove |
| Events | ↑↓ PgUp PgDn, Home/End, mouse wheel, c | scroll, top/follow, clear |
| SIP messages | ↑↓ PgUp PgDn, Home/End, n/p, ←→, c | scroll, top/follow, next/prev message, pan, clear |

Dialled numbers are saved, newest first (up to 100), to `recent.toml` next to `config.toml`.
A number isn't added again if it matches the most recent entry.

The dialpad stays disabled until the active account is registered. The Controls buttons
(Call/Answer, Hang up/Reject/Cancel, Mute, Clear) change with the call state and grey out when
unavailable.

The mouse works too: click keypad keys, buttons, accounts or panels, and use the wheel to
scroll the SIP messages. While the mouse is captured, hold Shift and drag to select text
in most terminals.

## Logs and exit

Each session appends to two files in `$XDG_STATE_HOME/rphone` (default
`~/.local/state/rphone`): `rphone-sip.log` (every SIP message in full) and `rphone-events.log` (everything in the
Events panel, with full timestamps). Set `log-files = false` under `[general]` to turn this off.

On exit (Ctrl-Q, F10, SIGTERM or SIGHUP) rphone hangs up any call, sends a
REGISTER with `Expires: 0`, and waits up to 15 s for the server to confirm before quitting.
If the terminal closes, it finishes the deregistration without a display.
Ctrl-C (or SIGINT) exits at once without touching the network; the registration then
lapses when the server's expiry runs out.

## Call recording

Set `record-calls = true` under `[general]` to record every call to
`$XDG_STATE_HOME/rphone/recordings` (default `~/.local/state/rphone/recordings`) as a
16 kHz, 16-bit stereo WAV. The left channel is what you sent (silent while muted) and the
right channel is the other party. Recording starts with the first audio, including early
media such as announcements before answer. Files are named with an RFC 3339 UTC start
time (`:` written as `-`), the other party's number and the account, e.g.
`2026-12-04T23-45-00Z_+61291645159_telstra.wav`.

## Audio and codecs

Audio is captured, and the ringer generated, at 16 kHz. Each microphone frame is resampled
to the negotiated codec's rate: passed through for AMR-WB, filtered down to 8 kHz for G.711,
or converted up to 48 kHz stereo for Opus. Received audio plays at whatever rate the codec
delivers. The Events panel shows the negotiated codec on each call.

By default the SDP offer is AMR-WB (PT 104 bandwidth-efficient and PT 105 octet-aligned,
16 kHz), then PCMA, PCMU and telephone-event. Override it per account with `allow`.
