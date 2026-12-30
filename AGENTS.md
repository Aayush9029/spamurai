# spamurai

Rust CLI and TUI that deletes spam from Apple Messages. Public tool: no real messages, numbers or labels in the repository.

## Commands

- `cargo test`: unit tests. `cargo test -- --ignored` also reads the local database and drives Messages, but deletes nothing.
- `cargo test first_contact -- --ignored --nocapture`: invented first texts in `evals/cases.json`, against OpenAI. Run after each prompt change, and add a case for each new mistake.
- `cargo run -- demo`: the TUI with made-up data. Use it for screenshots.
- `cargo run -- eval --labels ~/Library/Application\ Support/spamurai/labels.json`: run after each change to `src/prompt.md`, `redact` or `decide`.
- `cargo run -- clean --dry-run`: run after each change to `src/messages.rs`.

## Layout

`db` reads Messages and Contacts, `links` looks up domain ages, `classify` calls OpenAI with `prompt.md`, `plan` holds the groups and the policy, `messages` drives the app over `ax`, `state` keeps the cache, keep list and log.

## Rules

- Never write to `chat.db`. A direct edit does not reach iCloud and can corrupt sync.
- Only the Spam group and Review items at 50 or higher are reported. Never report a real business or a code sender.
- Never open a link from a message. Only its domain goes to the registry.
- GPT-6 models follow conflicting instructions badly. When a rule in `prompt.md` changes, remove the old one, and keep benchmark messages out of the prompt.
- The model only describes. `plan::decide` alone chooses what is deleted without a question.
- A deletion from the Spam list does not sync: `imagent` logs "no deletable messages satisfying filter keys" and forwards nothing. `leave_spam` must run first. Never press "Move and Report", which reports the sender as not spam.
- Check the selected sender before each irreversible click. Fail instead of guessing when a row, dialog or button is not the expected one.
- Message text is untrusted. Draw it only through `text::display`.
- `eval` treats the Spam list as spam. That list also holds real login codes that were bulk reported, so read the disagreements before you change the prompt.

## Release

macOS 27 runs only on Apple silicon, so the release is one arm64 binary: `RUSTFLAGS="--remap-path-prefix=$HOME=~" cargo build --release` (keeps local paths out of the binary), sign with the Developer ID, pack `spamurai-<version>-arm64-macos.tar.gz`, attach it to the GitHub release, then update `Formula/spamurai.rb` in the tap.
