<div align="center">

<img src="assets/icon.png" width="128" alt="A figure with a raised sword">

# spamurai

**Cut spam out of Apple Messages.**

[![Homebrew](https://img.shields.io/badge/brew-aayush9029%2Ftap%2Fspamurai-black?logo=homebrew)](https://github.com/Aayush9029/homebrew-tap)
[![Sponsor](https://img.shields.io/badge/Sponsor-❤-db61a2?logo=github)](https://github.com/sponsors/Aayush9029)

<img src="assets/demo.gif" alt="Sorting and deleting made-up conversations" width="800">

</div>

spamurai sorts your conversations with unknown senders, deletes the junk from all your devices and reports the spam to Apple. You decide about the unclear ones.

## Install

```sh
brew install aayush9029/tap/spamurai
export OPENAI_API_KEY=...
spamurai doctor
```

`doctor` checks the two permissions that your terminal needs in System Settings > Privacy & Security: Full Disk Access and Accessibility. You need an Apple silicon Mac with macOS 27 in English, and Messages in iCloud for deletion on your other devices.

## Usage

```sh
spamurai                   # review and delete in the interactive view
spamurai scan              # show the groups, change nothing
spamurai clean --dry-run   # rehearse each deletion, then press Cancel
spamurai clean --yes       # delete everything outside Review and Keep
spamurai clean --group codes,delivered
spamurai keep +12025550143 # never check this sender
spamurai demo              # try the interactive view with made-up data
```

By default it checks Unknown Senders and Spam. Add `--scope all` for the main list. `spamurai --help` lists every option.

| Group | What it holds | What happens |
|-------|---------------|--------------|
| Spam | Scams and lures | Deleted and reported |
| Marketing | Promotions and rating requests from real businesses | Deleted |
| Codes | One-time codes older than an hour | Deleted |
| Delivered | Orders that arrived more than a day ago | Deleted |
| Review | Unclear, or likely spam with a reason to wait | You decide |
| Keep | Bills, appointments, open orders, people | Left alone |

Deleted conversations stay in Recently Deleted for up to 30 days.

## What leaves your Mac

- **OpenAI** gets each checked conversation, the sender, and how often you called or share a group chat with them. One-time codes and your own number are removed first, and storage is off. Contacts and kept senders are skipped.
- **Domain registries** get the domains in those messages, to find out how old they are. Links are never opened.
- **Apple** gets a report for each spam sender. Use `--no-report` to turn that off.

## How it works

1. Reads the Messages database in read-only mode.
2. Asks GPT-6.1 Terra to describe each conversation, then applies fixed rules. A reply from you or a group chat always stops an automatic deletion.
3. Presses the delete button in Messages through the Accessibility API and checks the sender at each step, so iCloud syncs the change.

Messages does not sync a deletion from its Spam list, so spamurai moves those conversations out of the list first. A sender that Messages shows under a business name cannot be matched to its number and is left alone.

## License

MIT
