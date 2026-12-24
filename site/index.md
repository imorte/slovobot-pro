# Slovobot

Every group chat has its legends.

Turn chat replies into WebP quote stickers with `/q`, track activity and reputation, and turn extra modules on only when your group wants them. Admin controls stay private in DM, noisy notices auto-delete, and every feature ships free under MIT.

Heads up: the hosted bot's in-chat replies, jokes, and profanity rules are written in Russian. Quote stickers, counters, and self-hosted forks work in any group.

- [Add to Telegram group](https://t.me/slovobot_pro_bot?startgroup=landing&admin=delete_messages)
- [Source code on GitHub](https://github.com/websanya/slovobot-pro)
- [Read the privacy policy](https://websanya.github.io/slovobot-pro/privacy-policy/)

## Up and running in 30 seconds

1. **Add to your group.** Use the button above. Telegram prompts you for admin rights right away so the bot can count messages and clean up noisy notices.
2. **Try one command.** Reply `/q` to any funny message for an instant sticker, reply `+` to rate someone, or check `/stat`.
3. **Configure quietly in DM.** New chats start with Stats, Quotes, and Reputation. Open `/help` for quick launchers or `/settings` to toggle modules privately in DM.

## Six modules plus built-in privacy

Commands stay out of your way until you need them. Pick a module below to see what it does, or expand the full command list at the bottom.

### Stats (`#stats`)

Counts group messages, media types, and frequent words with interactive period tabs (Today, 7 days, 30 days, All time). Forwards and DMs stay out of group word counts, and edits reconcile cleanly without duplicates.

Try it · Send `/stat` for group activity with period tabs, `/me` for your own contribution and PNG stat card, or `/top` for frequent chat words.

- Switch `/stat` between overview and Top Members across four time windows.
- Tap the Card button under `/me` to render a dark-glass PNG summary card on demand.
- In a DM with the bot, `/me` aggregates your stats across shared groups.
- Word counts skip commands, links, and short filler words so `/top` stays readable.
- Admins toggle the Stats module, daily 21:55 chat summaries, and Sunday weekly digests (20:00 chat time) in private `/settings`.

### Reputation (`#reputation`)

Reputation rewards helpful messages without score inflation. Thumbs-up and thumbs-down Telegram reactions work out of the box, and admins can add custom words or emoji triggers.

Try it · Reply to any message with `+`, `-`, `+3`, or `5/10`, react with 👍 or 👎, then check `/rating`.

- Single `+` and `-` votes are free. Multi-point votes (`+3` or `5/10`) spend the same points from the giver and scale their cooldown.
- A member's balance never drops below zero, and trying to push someone negative returns a short explanation instead of silence.
- Reply `/tag <label>` (up to 16 chars, no emoji) to start a chat vote that sets a Telegram member tag via `setChatMemberTag` with quorum, member veto, and admin `/untag`.
- Admins can silence reputation reply notices with `/rating_switch` while keeping scores counted.
- Admins manage custom words and emoji reactions with `/rating_commands` or toggle notices in private `/settings`.

### Quotes & Stickers (`#quotes`)

Turn chat moments into crisp quote stickers rendered directly on CPU. Every group sticker replies to the original message, removes the `/q` trigger when cleanup is on, and adds a cross-client controls panel (including native macOS Telegram) with a Save-to-Pack voting button.

Try it · Reply `/q` to any memorable message (or `/q 3` to chain three messages) to turn it into a tight WebP sticker.

- Five unique member votes (or one admin tap) save any `/q` quote straight into the group's sticker pack.
- Supports glass and classic bubbles, Telegram partial quotes in an accent frame, admin badges, and Forum topic pills.
- Renders polls, voice waveforms, video notes, documents, audio tracks, albums, custom emoji, and Twemoji. Shows sticker and GIF previews, available public profile photos when the main avatar is hidden, and active Telegram Premium status emoji next to sender names.
- Switch output with `/q i` (backdrop image), `/q t` (text only), or `/q nr` (no reply header), and check `/qtop` for most-used stickers.
- Admins preview and switch styles in private `/settings` (or `/qsettings`) and manage group packs with `/qs`, `/qd`, `/qpos`, and `/qpack`.

### Daily Games (`#daily`)

Daily chat draws pick one winner per calendar day in the group's timezone, play suspense inside a single edited message, and award a custom 512x512 WebP sticker with the winner's avatar.

Try it · Join the chat pool with `/reg` (or tap the Join button), then roll `/human` once a day.

- Automatic daily draw runs at 12:00 chat time when enabled and skips groups with fewer than two active players.
- Tracks doubles, hat-tricks, and streaks. Repeat calls on the same day answer quietly without pinging again.
- Browse group leaderboards and records in `/day_stats` by month, year, or all time, and opt out permanently with `/unreg`.
- Russian-language groups can also enable the second ironic daily title in `/day_settings`.
- Admins configure timezone, pool mode, auto-draw hour, stickers, and enabled games in `/day_settings` or private `/settings`.

### Challenges (`#challenges`)

Two lightweight social games add friendly pressure without spamming the chat. Every streak, Hall of Fame entry, and crown stays strictly scoped to that group.

Try it · Check who holds the crown with `/toxic`, or start a profanity-free streak with `/nomat`.

- `/toxic` displays how long the current holder has worn the crown alongside the group's Hall of Fame.
- `/nomat` separates active streaks from chat records and includes one-tap Start and Leave buttons.
- `/words_top` ranks slang, profanity, toxic, and chat top-word usage (with admin-editable `/words_dict`), while `/taboo` runs timed no-banned-words rounds without resetting `/nomat`.
- The profanity filter checks new messages and edits against Russian morphology, transliteration, masks, and split words; admins can undo false resets within 48 hours via `/pardon`.
- Admins toggle hardcore checking with `/nofuck_hardcore` and pardon false hits with `/pardon`.

### Jokes & Memes (`#fun`)

When chat slows down, grab a fresh joke from anekdot.ru, an optional AI joke, or a rated GIF or sticker with inline vote and next-item buttons.

Try it · Fetch a Russian joke with `/anek` (or `/anek best`), pull a GIF with `/gif`, or browse stickers with `/sticker`.

- `/anek` supports `fresh`, `best`, `old`, `month`, `year`, specific years like `2004`, and keyword search, with a Next button on every post.
- `/ia` generates a joke on your topic when an OpenAI-compatible API key is configured. Everything else works without external AI keys.
- `/gif` (and `/gif new` for rating) shares a server-wide GIF pool by default (`GIF_POOL_SCOPE=global`), while `/sticker` and `/sticker top` stay isolated per chat.
- Inline mode (`@slovobot_pro_bot gif`, `anek`, or `q <text>`) lets you drop approved GIFs, jokes, or instant formatted quotes from any chat input box.
- Admins can turn group GIF commands off or back on with `/gif_off`, or disable the whole module in private `/settings`.

### Mini App & Quiz (`#miniapp`)

A Telegram Mini App embedded inside the same Rust binary: daily Guess the Quote and group games, period stats, reputation, Gold Pool quote search, privacy controls, and admin settings in one interface.

Try it · Run `/app` in any group to open the 5-tab Mini App (Home, Stats, Play, Quotes, More) directly over the chat.

- Five tabs (Home, Stats, Play, Quotes, More) bring stats, reputation, daily games, `/nomat`, quote search, `/privacy`, and `/admin/settings` into one native HUD.
- Daily 5-quote rounds use the same deterministic seed for every member, with speed bonus, streaks, 50/50 hints, and anti-copy QuotLy glass cards.
- Party mode adds unlimited 3-life runs with Gold Pool (stickerpack quotes, available even with `archive_texts = FALSE`), Fresh, and Archaeology filters.
- Privacy stays fail-closed: `initData` HMAC verification, live `getChatMember` checks, `/quiz_off` opt-out, and instant `/forget_me` scrubbing (including quote sticker contexts).
- `/app` lives in the Core module and respects per-module toggles; admins can manage chat settings directly inside the Mini App or in private `/settings`.

### Bot & Privacy (`#core`)

New groups start clean with Stats, Quotes, and Reputation enabled; admins turn other modules on or off in private `/settings` or the Mini App so group chats stay uncluttered. Phone numbers from contacts and exact GPS coordinates from shared locations are never written to the database.

Try it · Open `/help` for the module menu with quick-launch buttons, `/app` for the Mini App, `/settings` for private admin controls, or `/privacy` for data rules.

- Universal DB-backed auto-cleanup removes untouched group bot replies after 7 minutes and their trigger commands 20 seconds later. Any reaction, reply, or content button tap cancels deletion.
- Private `/settings` and `/app` use Bot API 10.2 user-only ephemeral replies (with safe fallback) and a one-shot Share-to-Chat button for private responses.
- Daily 21:55 chat summaries (computed locally from PostgreSQL without external LLMs) and Sunday 20:00 weekly digests keep active groups recapped without noise.
- Any member can wipe all of their archived message texts in a chat (or pick a chat in DM) with `/forget_me` while keeping aggregate counters intact.
- Admins configure modules, privacy, auto-cleanup, daily summaries, home topic, digests, and cooldowns from private `/settings` or the Mini App.

## Complete command reference grouped by module

| Command | Module | Who | What it does |
| --- | --- | --- | --- |
| `/stat` | Stats | Everyone | Group activity summary with period tabs (Today, 7d, 30d, All time) and Top Members. |
| `/me` | Stats | Everyone | Your personal stats in this group (with a PNG card button), or across shared groups in DM. |
| `/top` | Stats | Everyone | Top 20 frequent words in the group with period tabs (or your personal lexicon in DM). |
| `/mat` | Stats | Everyone | Group profanity leaderboard by share, count, or cleanest speaker (`/mat me`, `/mat quiz`). |
| `/rating` | Reputation | Everyone | Group reputation leaderboard. |
| `/rating_commands` | Reputation | Everyone | View or configure custom reputation words and emoji reactions. |
| `/rating_switch` | Reputation | Admin | Toggle reputation reply notifications in the chat. |
| `/tag` | Reputation | Everyone | Start a chat vote to set a member tag (up to 16 chars, no emoji). |
| `/untag` | Reputation | Everyone | Remove a member tag (instant for admins, or vote for members). |
| `/q` | Quotes & Stickers | Everyone | Render a quote WebP sticker with a Save-to-Pack voting button. |
| `/qs` | Quotes & Stickers | Admin | Save a sticker, photo, or quote into the group sticker pack. |
| `/qd` | Quotes & Stickers | Admin | Remove a sticker from the group sticker pack. |
| `/qpack` | Quotes & Stickers | Admin | List, create, rename, switch, link, or import group sticker packs. |
| `/qpos` | Quotes & Stickers | Admin | Move a sticker to a specific position inside the pack. |
| `/qtop` | Quotes & Stickers | Everyone | Most-sent stickers and packs in the chat over 7 days, 30 days, or all time. |
| `/qsettings` | Quotes & Stickers | Admin | Configure quote bubble style, backdrop, partial quote, reply, and media options. |
| `/human` | Daily Games | Everyone | Run the daily Human of the Day draw (once per chat calendar day). |
| `/reg` | Daily Games | Everyone | Join the chat's daily games participant pool. |
| `/unreg` | Daily Games | Everyone | Opt out permanently from the chat's daily games pool. |
| `/day_stats` | Daily Games | Everyone | Unified daily games leaderboard, records, game switcher, and Join/Leave buttons. |
| `/day_settings` | Daily Games | Everyone | Configure daily games timezone, pool mode, auto-draw hour, and stickers. |
| `/toxic` | Challenges | Everyone | Show who holds the Toxic crown, how long they have held it, and the Hall of Fame. |
| `/nomat` | Challenges | Everyone | Start or check your profanity-free streak, active list, and chat records. |
| `/nofuck_hardcore` | Challenges | Admin | Toggle hardcore checking for edits of older messages. |
| `/pardon` | Challenges | Admin | Undo a false profanity reset within 48 hours. |
| `/words_top` | Challenges | Everyone | View chat rankings by word category (slang, profanity, toxic, top words). |
| `/words_dict` | Challenges | Everyone | View or edit custom slang and toxic word lists for the chat. |
| `/taboo` | Challenges | Everyone | Start a timed no-banned-words challenge round for the chat. |
| `/anek` | Jokes & Memes | Everyone | Fetch a Russian joke from anekdot.ru by category, year, or search. |
| `/ia` | Jokes & Memes | Everyone | Generate a joke with an optional OpenAI-compatible API. |
| `/gif` | Jokes & Memes | Everyone | Send an approved GIF from the shared server pool (`/gif new` for unrated voting). |
| `/gif_off` | Jokes & Memes | Admin | Disable or re-enable GIF commands in the group. |
| `/sticker` | Jokes & Memes | Everyone | Send a sticker from the chat pool (`/sticker top` for frequent stickers). |
| `/quiz_off` | Mini App & Quiz | Everyone | Opt your messages out of (or back into) the Guess the Quote game. |
| `/start` | Bot & Privacy | Everyone | Show the welcome card in a group or quick guide in DM. |
| `/help` | Bot & Privacy | Everyone | Open the interactive module menu with quick-launch buttons. |
| `/settings` | Bot & Privacy | Admin | Open the private DM admin settings panel for this group. |
| `/changelog` | Bot & Privacy | Everyone | Show recent release notes inside Telegram. |
| `/changelog_post` | Bot & Privacy | Admin | Enable or disable automatic release posts in the chat. |
| `/changelog_status` | Bot & Privacy | Everyone | Check whether release announcements are enabled for this chat. |
| `/cooldown` | Bot & Privacy | Everyone | Inspect or configure per-chat, per-command, and per-user rate limits. |
| `/privacy` | Bot & Privacy | Everyone | Inspect or change text archiving, stats-only mode, and wipe-on-leave. |
| `/forget_me` | Bot & Privacy | Everyone | Erase all of your archived message texts in the current chat (or pick a chat in DM). |
| `/cleanup` | Bot & Privacy | Everyone | Inspect or configure the auto-delete timer for noisy bot replies. |
| `/app` | Bot & Privacy | Everyone | Open the Telegram Mini App (Guess the Quote game and Chat Wrapped stats). |
| `/del` | Bot & Privacy | Everyone | Delete a bot reply in the chat (reply to it or remove your latest bot reply). |
| `/summary` | Bot & Privacy | Everyone | Show the latest saved evening summary privately (with a Share to chat button). |

## Self-hosting and technical stack

You don't have to rely on the public instance. Run your own copy on any Linux VPS with Docker Compose and PostgreSQL 18 or 19.

- **Single modular Rust binary.** Static musl binary in a ~40 MB distroless image (non-root UID 10001, read-only FS). Compile all six modules or pick a lean slice with Cargo feature flags.
- **PostgreSQL 19 core.** Atomic advisory-locked daily draws, idempotent ingest, durable restart-safe cleanup queue, and streaming `pg_dump` backups.
- **Observable in production.** Structured JSON logs without secrets, Prometheus `/metrics` with zero-PII aggregate counters, `/livez` and `/readyz` probes, and optional OTLP/HTTP traces.
- **Verified supply chain.** Multi-arch amd64 and arm64 GHCR images gated by Trivy, CycloneDX SBOM artifacts, and SLSA build provenance attestations.

```sh
git clone https://github.com/websanya/slovobot-pro.git
cd slovobot-pro
cp .env.example .env
# Set POSTGRES_PASSWORD and TELOXIDE_TOKEN in .env
docker compose up -d --build
```

### Requirements

- PostgreSQL 18 or newer (the default Compose stack pins PostgreSQL 19 Alpine).
- Group Privacy disabled in BotFather (or admin rights in the group) so Telegram delivers ordinary messages for `/stat` and `/q N`.
- Optional OpenAI-compatible API key only if you want `/ia`. Every other module works offline from external AI providers.

### Honest boundaries

- No web dashboard or paid tiers. Configuration lives in `config.toml`, env vars, and Telegram admin commands.
- No cross-chat user tracking. Daily pools, profanity streaks, sticker pools, auto-cleanup timers, and privacy settings stay scoped per chat (GIFs share a server-wide pool unless `GIF_POOL_SCOPE=chat`).
- Media files aren't bulk-copied to disk. The archive keeps Telegram file IDs and fetches assets on demand for quotes.

## Open source and contributing

### Contribute on GitHub

Spotted a bug, a false positive in the profanity rules, or have an idea for a new command? Open an issue or send a pull request. Stars also help other group admins find the bot.

### Credits and license

The original idea of Slovobot and most of its mechanics belong to [LuckyCoders](https://github.com/LuckyCoders). This open-source Rust rewrite is built and maintained by Alexander Goncharov (websanya) under the MIT license.

Contributors on GitHub include [imorte](https://github.com/imorte), [LuckyCoders](https://github.com/LuckyCoders), [Dmitrii Kopenkin](https://github.com/kopenkinda), and [EdemBey](https://github.com/EdemBey).

Every module stays free and open. Check the changelog on GitHub or open `/changelog` inside Telegram to follow releases.

## Frequently asked questions

### Why does the bot ask for admin rights when added?

Telegram hides ordinary group messages from regular bots unless Group Privacy is off or the bot is an admin. Admin status also enables reaction tracking and automatic cleanup of noisy bot replies.

### Does the bot spam the chat with reputation and menu messages?

Reputation notices and hints expire after 45 seconds by default. When cleanup is on, interactive menus expire after at least two minutes of inactivity. Cooldown notices have their own expiry, which can still apply when chat cleanup is off.

### Can a member erase their own archived messages?

Yes. Running `/forget_me` inside a group immediately wipes that member's archived message texts in that chat while keeping overall counters intact. Admins can also enable stats-only mode in `/privacy`.

### How do daily draws avoid spam and spoilers?

Each game rolls at most once per calendar day in the group's timezone, animates suspense inside a single edited message, replies quietly without pinging on repeat calls, and respects permanent `/unreg` opt-outs.

### Can I run Slovobot on my own server?

Yes. Clone the repo, set `POSTGRES_PASSWORD` and `TELOXIDE_TOKEN` in `.env`, and run `docker compose up -d`. Multi-arch GHCR images are published on every tagged release.
