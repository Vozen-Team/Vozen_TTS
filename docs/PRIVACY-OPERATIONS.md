# Privacy operations (Vozen TTS)

Operator procedures that the privacy policy and terms rely on. Keep this file in step with the
code; it describes what the bot actually does.

## Report that a user is under 13

Vozen TTS is for people aged 13 or older, and at least the age of digital consent in their
country (13 to 16 in the EU). When someone reports a younger user:

1. Get the user's Discord ID (17 to 20 digits). Do not store the report anywhere else.
2. Sign in to the owner panel and call the owner-only endpoint:

   ```sh
   curl -X POST https://<api-host>/api/admin/privacy/block \
     -H "Authorization: Bearer <owner session token>" \
     -H "Content-Type: application/json" \
     -d '{"id":"<discord user id>","action":"erase_and_block"}'
   ```

   The reply is `{"ok":true}`. In one transaction this:
   - erases everything `/privacy erase` erases (voice settings, nickname, abbreviations,
     pronunciations, birthday, game scores, voice effects, statistics, opt-outs, transcription
     consent, vote rewards, giveaway entries, awards and DMs, translation preferences and usage
     counters);
   - adds the account to the processing block list.
3. Paid entitlements and payment records are kept, as with `/privacy erase`, because they are
   financial records. Refunds and cancellations for a minor are handled by hand in Stripe.

While the account is blocked, Vozen TTS:
- ignores its messages, slash commands, buttons and modals;
- refuses message commands (Speak, Translate, Transcribe) on its messages;
- does not greet it by name in voice;
- does not transcribe its speech, even inside a running `/transcribe` session;
- gives no vote reward and no giveaway entry for its top.gg votes, and refuses the free giveaway
  entry;
- refuses its sign-in on the website's account and billing API (`/api/account/*`,
  `/api/billing/*`).

Gateway events are checked against an in-memory copy of the block list refreshed every 10 seconds,
so a new block applies to messages and commands within 10 seconds; the erase is immediate.

The block list stores only a SHA-256 of the Discord ID with a fixed prefix, never the raw ID. That
is pseudonymisation, not anonymisation: the hash is unkeyed, so someone holding the database and a
candidate ID can test it. The block is not removed by `/privacy erase`.

To lift a block created by mistake (the erased data is not restored):

```sh
curl -X POST https://<api-host>/api/admin/privacy/block \
  -H "Authorization: Bearer <owner session token>" \
  -H "Content-Type: application/json" \
  -d '{"id":"<discord user id>","action":"unblock"}'
```

Not covered here: the server dashboard (it only edits server settings, never personal rows, but
still accepts the account's Discord login), existing Stripe subscriptions (renewal webhooks keep
working), and the Vozen Helper and Vozen Music bots, which keep their own data. Repeat the
procedure there.

## Live transcription (`/transcribe`)

- Only members who press **Consent to be transcribed** are transcribed. The consent text states
  that the person is at least 13 and at least the age of digital consent in their country.
- When transcription starts, the bot posts the announcement (text) and speaks a notice in the
  call. Whenever someone joins the call while it runs, the bot posts a notice that mentions them
  (in the voice channel chat, or the announcement channel if it cannot post there) and speaks the
  notice again. A member who rejoins within 60 seconds is not announced twice.
- While it runs, the announcement message says transcription is ON and, where the bot has the
  Set Voice Channel Status permission, the voice channel status shows "🔴 Live transcription ON
  (Vozen)". Both are cleared when transcription stops. If the bot process stops unexpectedly, the
  status can remain until the channel empties, but the session is not resumed and nothing is
  recorded.
- The bot deafens itself as soon as it has joined a call. It undeafens only when a transcription
  starts and deafens again when it stops.
- Transcripts are attributed using Discord's per-member audio streams, which arrive already
  tagged with the member's user ID. While live transcription is enabled on the bot, it keeps the
  stream number and user ID of the people in the current call in memory, without any audio, and
  forgets them when the call ends. Vozen never analyses a voice to find out who is speaking.
  **Never add speaker identification, diarization, voiceprints or any other voice biometrics**:
  that would be biometric processing (GDPR art. 9, Illinois BIPA) and is excluded by policy.
