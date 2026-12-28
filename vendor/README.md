# Temporary Songbird dependency override

Songbird 0.6.0 is copied from its published crates.io package. The initial override
changed only the ringbuf requirement in the normalized Cargo.toml from 0.4 to 0.5.3;
this candidate additionally carries the separately reviewed source changes below. This selects the upstream repair for RUSTSEC-2026-0293 without
writing a local unsafe buffer implementation. Original file hashes and the
upstream revision are retained for review. The upstream ISC license is included.

Remove this override once a compatible Songbird release accepts patched ringbuf.
Do not edit vendored implementation files without a separate reviewed change.
The remaining crypto/MLS advisories are not resolved by this override. Passing
compilation and synthetic tests does not replace a production voice canary.

## Reviewed voice input and lifecycle changes

The additional Songbird patch makes untimed cancellation remove only the relevant
handler, rejects failed transport authentication before receive-state allocation,
and bounds payload/padding slices while retaining raw Pass mode. Exact source
replacements and direct regression tests are recorded in `songbird-provenance.json`.
`tools/check-vendored-voice.mjs` reconstructs every original upstream file before
checking its retained hash; implementation changes are not hidden by new hashes.

The additive CI gate temporarily enrolls Songbird for the selected offline
`security_tests` after the normal workspace gates. A synthetic PCM file permits
compiling an unrelated upstream helper whose resource is absent from the published
crate; that helper is not claimed as tested. The original workspace manifest and
lockfile are restored on exit, and existing locked packages must remain unchanged.
These tests use no Discord credentials or external media downloads. Full CI and
production checks remain release requirements.

Two further corrections concern long calls, and neither changes normal playback. When
a call that started without encryption turns it on, the session is created under a
single lock; the published code took the same lock twice, which blocked the voice task
and then the audio thread that it shares with other servers. A voice websocket that
ends, or is closed without a status code, is now reported as closed and resumable
instead of as "no message yet", which made a join or resume loop without a pause. No
log shows that either has happened in production. Test both in a real call before
release.

The numbers of a speaker's packets wrap after 65535. The published code took the last
number before the wrap for 65535 lost packets and decoded all of them at once, on a
thread that also serves Discord. In production this held the whole bot for 5 to 10
seconds, about once in 22 minutes of speech of each speaker (measured with perf on
2026-12-27). That comparison gave zero for every other packet, so it is removed; real
losses are still concealed one tick at a time.

## Experimental MLS dependency upgrade

Davey 0.1.4 is also copied from its published package, with the MIT license and
original file hashes. The documented session API adaptation replaces the old
`StageCommitError::OwnCommit` branch with `ProcessedMessageContent::OwnPendingCommit`.
OpenMLS now authenticates the echoed commit against the pending confirmation tag
before returning that result; mismatches remain errors. A separate test module
checks own-commit merge, Welcome, authenticated audio and external-sender rejection;
trace statements that printed media key seeds and derived secrets are removed from
the session, ratchet and KDF helpers. Cryptographic calculations remain unchanged.
The three OpenMLS requirements move to OpenMLS 0.9.2 / credentials 0.6.0 /
RustCrypto provider 0.6.0. Actual Discord interoperability remains unproven.
Do not deploy this experiment on the strength of a lower advisory count alone.
The crypto-bigint advisory remains; optional lockfile dependencies can retain
other matches. Keep this experiment separate from the reviewed ringbuf candidate.

The `davey/tests/legacy-peer` fixture is a separate workspace using the unmodified
published Davey 0.1.4 and OpenMLS 0.8.1. Its locked legacy dependencies are for
interoperability testing only, not the production dependency graph. CI builds it
before the Davey tests and sets `VOZEN_LEGACY_DAVE_PEER` to its executable. The
test exchanges Welcome, epoch authenticator and encrypted synthetic frames between
the two implementations over bounded local pipes; it uses no Discord credentials.
The test reaps its child on success or failure, with a five-minute CI step limit.

## Experimental coordinated RustCrypto upgrade

This candidate pins the upstream OpenMLS credentials, crypto provider and traits
to commit `be248d4b1306d87a641ce24ed0ffcab2b27967f6`. The provider uses published
HPKE 0.8 / P-256 and P-384 0.14, selecting crypto-bigint 0.7.10. Davey's key-pair
helper follows P-256 0.14's documented `Generate`/`to_sec1_point` API; its obsolete
rand 0.8 dependency is removed. No cryptographic primitive is implemented locally.
The same patches and dependency pins apply to the separate Davey test workspace.

The production lockfile has zero RustSec matches in the recorded audit; the
standalone Davey lock still includes two optional pyo3 matches, and the isolated
legacy peer deliberately keeps its original vulnerable dependencies as a test
control. Neither is the production graph. Scanner results do not establish
compatibility or security. This upstream revision is not a published OpenMLS
provider release; retain draft status until Linux CI, cross-version tests,
independent review and a real Discord voice canary are complete.
