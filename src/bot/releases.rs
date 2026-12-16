use std::time::Duration;

use sqlx::PgPool;
use teloxide::RequestError;
use teloxide::types::{ChatId, MessageId};
use tracing::warn;

use crate::bot::handlers::handle_chat_migration;
use crate::bot::telegram::send_content_html;
use crate::bot::{AppBot, AppState};
use crate::error::{AppError, AppResult};
use crate::features::text::escape_html;

const CHANGELOG: &str = include_str!("../../CHANGELOG.md");
const CHANGELOG_LINK: &str = "<a href=\"https://github.com/websanya/slovobot-pro/blob/main/CHANGELOG.md\">Полный список изменений</a>";
const USER_NOTES_HEADING: &str = "### Для пользователей";

fn version_parts(version: &str) -> Option<[i32; 3]> {
    let mut parts = version.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    if parts.next().is_some() {
        return None;
    }
    Some(version)
}

fn releases() -> impl Iterator<Item = (&'static str, &'static str)> {
    CHANGELOG.split("\n## [").skip(1).filter_map(|section| {
        let (heading, notes) = section.split_once('\n')?;
        let (version, _) = heading.split_once(']')?;
        version_parts(version)?;
        Some((version, notes))
    })
}

/// Inline Markdown of a changelog line: `` `code` `` becomes `<code>`, `[text](https://...)`
/// becomes `<a href="...">text</a>`, relative links `[text](path)` render as plain `text`,
/// and everything else is HTML-escaped.
fn push_inline(reply: &mut String, text: &str) {
    let mut rest = text;
    while !rest.is_empty() {
        let code_pos = rest.find('`');
        let link_pos = rest.find('[');
        if let Some(c) = code_pos
            && link_pos.is_none_or(|l| c < l)
        {
            let (before, after_open) = rest.split_at(c);
            let after_open = &after_open[1..];
            if let Some((literal, tail)) = after_open.split_once('`') {
                reply.push_str(&escape_html(before));
                reply.push_str("<code>");
                reply.push_str(&escape_html(literal));
                reply.push_str("</code>");
                rest = tail;
            } else {
                reply.push_str(&escape_html(before));
                reply.push('`');
                rest = after_open;
            }
        } else if let Some(l) = link_pos {
            let (before, from_bracket) = rest.split_at(l);
            if let Some((label, url, tail)) = parse_markdown_link(from_bracket) {
                reply.push_str(&escape_html(before));
                if url.starts_with("https://") || url.starts_with("http://") {
                    reply.push_str("<a href=\"");
                    reply.push_str(&escape_html(url));
                    reply.push_str("\">");
                    reply.push_str(&escape_html(label));
                    reply.push_str("</a>");
                } else {
                    reply.push_str(&escape_html(label));
                }
                rest = tail;
            } else {
                reply.push_str(&escape_html(before));
                reply.push('[');
                rest = &from_bracket[1..];
            }
        } else {
            reply.push_str(&escape_html(rest));
            return;
        }
    }
}

fn parse_markdown_link(s: &str) -> Option<(&str, &str, &str)> {
    let rest = s.strip_prefix('[')?;
    let (label, after_label) = rest.split_once("](")?;
    if label.contains('[') || label.contains('\n') {
        return None;
    }
    let (url, tail) = after_label.split_once(')')?;
    if url.is_empty() || url.contains(char::is_whitespace) {
        return None;
    }
    Some((label, url, tail))
}

/// Extract the dedicated `### Для пользователей` subsection if present in a release entry.
fn extract_user_notes(notes: &str) -> Option<&str> {
    let mut in_section = false;
    let mut start = None;
    let mut offset = 0usize;
    for line in notes.split_inclusive('\n') {
        let trimmed = line.trim();
        if !in_section {
            if trimmed == USER_NOTES_HEADING {
                in_section = true;
                start = Some(offset + line.len());
            }
        } else if trimmed.starts_with("### ") {
            return start.map(|s| notes[s..offset].trim());
        }
        offset += line.len();
    }
    start.map(|s| notes[s..].trim())
}

fn append_bullets(reply: &mut String, source: &str, limit: usize) {
    for note in source
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .take(limit)
    {
        reply.push_str("• ");
        push_inline(reply, note.trim());
        reply.push('\n');
    }
    reply.push('\n');
}

/// Compact user-facing notes for `/changelog`: renders the `### Для пользователей` subsection
/// in full when available, or up to 5 bullets without mid-markup truncation for older releases.
fn append_notes(reply: &mut String, notes: &str) {
    match extract_user_notes(notes) {
        Some(user_section) => append_bullets(reply, user_section, usize::MAX),
        None => append_bullets(reply, notes, 5),
    }
}

/// Release announcement notes: prefers the plain-language `### Для пользователей` subsection
/// when present so chat members receive readable updates without internal engineering jargon;
/// falls back to full structured notes for older entries without that subsection.
fn append_release_notes(reply: &mut String, notes: &str) {
    if let Some(user_section) = extract_user_notes(notes) {
        append_bullets(reply, user_section, usize::MAX);
        return;
    }
    let mut started = false;
    let mut gap = false;
    for line in notes.lines().map(str::trim_end) {
        // Blank lines separate blocks; Markdown link definitions are not post content.
        if line.trim().is_empty() || (line.starts_with('[') && line.contains("]: ")) {
            gap = started;
            continue;
        }
        if gap {
            reply.push('\n');
            gap = false;
        }
        started = true;
        if let Some(heading) = line.strip_prefix("### ") {
            reply.push_str("<b>");
            push_inline(reply, heading.trim());
            reply.push_str("</b>\n");
        } else if let Some(item) = line.strip_prefix("- ") {
            reply.push_str("• ");
            push_inline(reply, item);
            reply.push('\n');
        } else {
            push_inline(reply, line.trim_start());
            reply.push('\n');
        }
    }
    reply.push('\n');
}

pub fn changelog_reply() -> String {
    let current = current_version().ok();
    let mut reply = String::new();
    for (version, notes) in releases()
        .filter(|(label, _)| {
            current
                .zip(version_parts(label))
                .is_none_or(|(cur, ver)| ver <= cur)
        })
        .take(2)
    {
        reply.push_str(&format!("<b>v{}</b>\n", escape_html(version)));
        append_notes(&mut reply, notes);
    }
    reply.push_str(CHANGELOG_LINK);
    reply
}

pub async fn subscription_enabled(pool: &PgPool, chat_id: ChatId) -> AppResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT release_notifications FROM chats WHERE chat_id = $1")
            .bind(chat_id.0)
            .fetch_one(pool)
            .await?,
    )
}

pub async fn toggle_subscription(
    pool: &PgPool,
    chat_id: ChatId,
    message_id: MessageId,
) -> AppResult<Option<bool>> {
    let current = current_version()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id.0)
        .execute(&mut *tx)
        .await?;
    let enabled = sqlx::query_scalar(
        "UPDATE chats
         SET release_notifications = NOT release_notifications,
             release_notification_command_id = $3,
             release_notification_version = CASE WHEN NOT release_notifications
                 THEN GREATEST(release_notification_version, $2) ELSE release_notification_version END
         WHERE chat_id = $1
           AND (release_notification_command_id IS NULL OR release_notification_command_id < $3)
           AND NOT EXISTS (SELECT 1 FROM chat_migrations WHERE old_chat_id = $1)
         RETURNING release_notifications",
    )
    .bind(chat_id.0)
    .bind(&current[..])
    .bind(message_id.0)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(enabled)
}

fn current_version() -> AppResult<[i32; 3]> {
    version_parts(env!("CARGO_PKG_VERSION"))
        .ok_or_else(|| AppError::Config("release notifications require a stable version".into()))
}

pub async fn announce_releases(bot: &AppBot, state: &AppState) -> AppResult<bool> {
    let pool = state.db.pool();
    let current = current_version()?;
    let subscribed = sqlx::query_as::<_, (i64, Vec<i32>)>(
        "SELECT chat_id, release_notification_version FROM chats
         WHERE release_notifications AND bot_status NOT IN ('left', 'kicked')
         AND release_notification_version < $1 ORDER BY chat_id",
    )
    .bind(&current[..])
    .fetch_all(pool)
    .await?;
    if subscribed.is_empty() {
        return Ok(false);
    }

    let mut pending = releases()
        .filter_map(|(label, notes)| Some((version_parts(label)?, label, notes)))
        .filter(|(version, _, _)| *version <= current)
        .collect::<Vec<_>>();
    pending.sort_unstable_by_key(|(version, _, _)| *version);

    let mut needs_retry = false;
    for (chat_id, mut checkpoint) in subscribed {
        for (version, label, notes) in &pending {
            if state.shutdown.is_cancelled() {
                return Ok(false);
            }
            if &version[..] <= checkpoint.as_slice() {
                continue;
            }
            let mut reply = format!("<b>Словобот v{label}</b>\n\n");
            append_release_notes(&mut reply, notes);
            reply.push_str(&format!("<a href=\"https://github.com/websanya/slovobot-pro/releases/tag/v{label}\">Релиз на GitHub</a> · {CHANGELOG_LINK}"));

            // Claim under transaction-scoped advisory lock, then commit before HTTP I/O.
            let claimed_rows = {
                let mut tx = pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(chat_id)
                    .execute(&mut *tx)
                    .await?;
                let claimed = sqlx::query(
                    "UPDATE chats SET release_notification_version = $2
                     WHERE chat_id = $1 AND release_notifications AND bot_status NOT IN ('left', 'kicked')
                     AND release_notification_version = $3",
                )
                .bind(chat_id)
                .bind(&version[..])
                .bind(&checkpoint)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                claimed.rows_affected()
            };
            if claimed_rows == 0 {
                needs_retry = true;
                break;
            }
            // Telegram doesn't offer an idempotency key. Keep the claim if delivery is ambiguous.
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                send_content_html(bot, state, ChatId(chat_id), None, None, &reply),
            )
            .await;
            let retry_after = matches!(
                &result,
                Ok(Err(AppError::Telegram(RequestError::RetryAfter(_))))
            );
            let migrated_to = match &result {
                Ok(Err(AppError::Telegram(RequestError::MigrateToChatId(new_id)))) => {
                    Some(new_id.0)
                }
                _ => None,
            };
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    if let AppError::Telegram(error) = &error {
                        state.metrics.record_telegram_error(error);
                    }
                    warn!(
                        chat_id,
                        release = label,
                        error_kind = error.kind_str(),
                        "release notification failed"
                    );
                }
                Err(_) => warn!(chat_id, release = label, "release notification timed out"),
            }
            if let Some(new_chat_id) = migrated_to {
                // Roll back the undelivered version claim on both IDs (covers concurrent migration)
                // and migrate the group row so the new supergroup inherits the subscription and post.
                let mut tx = pool.begin().await?;
                let (lock_a, lock_b) = if chat_id < new_chat_id {
                    (chat_id, new_chat_id)
                } else {
                    (new_chat_id, chat_id)
                };
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(lock_a)
                    .execute(&mut *tx)
                    .await?;
                if lock_b != lock_a {
                    sqlx::query("SELECT pg_advisory_xact_lock($1)")
                        .bind(lock_b)
                        .execute(&mut *tx)
                        .await?;
                }
                sqlx::query(
                    "UPDATE chats SET release_notification_version = $2
                     WHERE chat_id = ANY($1) AND release_notification_version = $3",
                )
                .bind([chat_id, new_chat_id])
                .bind(&checkpoint)
                .bind(&version[..])
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                if let Err(err) = handle_chat_migration(state, chat_id, new_chat_id).await {
                    warn!(
                        old_chat_id = chat_id,
                        new_chat_id,
                        error_kind = err.kind_str(),
                        "failed to migrate chat after MigrateToChatId during release post"
                    );
                }
                needs_retry = true;
                break;
            }
            if retry_after {
                let mut tx = pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(chat_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE chats SET release_notification_version = $2 WHERE chat_id = $1
                     AND release_notifications AND release_notification_version = $3",
                )
                .bind(chat_id)
                .bind(&checkpoint)
                .bind(&version[..])
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                needs_retry = true;
                break;
            }
            checkpoint = version.to_vec();
        }
    }
    Ok(needs_retry)
}

#[cfg(test)]
mod tests {
    use super::{
        append_notes, append_release_notes, changelog_reply, extract_user_notes, releases,
    };

    #[test]
    fn release_notes_preserve_inline_code_links_and_escape_html() {
        let mut reply = String::new();
        append_notes(
            &mut reply,
            "- `/changelog_post` & <release> [отчет](docs/LOADTEST_REPORT.md) и [сайт](https://example.com)",
        );
        assert_eq!(
            reply,
            "• <code>/changelog_post</code> &amp; &lt;release&gt; отчет и <a href=\"https://example.com\">сайт</a>\n\n"
        );
    }

    #[test]
    fn release_posts_prefer_user_notes_subsection() {
        let notes = "\n### Для пользователей\n\n- Пункт 1 с /cooldown.\n- Пункт 2.\n- Пункт 3.\n- Пункт 4.\n- Пункт 5.\n- Пункт 6.\n\n### Для разработчиков\n\n- Внутренняя миграция `0015`.\n";
        let mut post = String::new();
        append_release_notes(&mut post, notes);
        assert_eq!(
            post,
            "• Пункт 1 с /cooldown.\n• Пункт 2.\n• Пункт 3.\n• Пункт 4.\n• Пункт 5.\n• Пункт 6.\n\n"
        );
        assert!(!post.contains("0015"));
    }

    #[test]
    fn release_posts_keep_the_whole_section_for_legacy_entries() {
        let long = "длинный пункт ".repeat(20);
        let notes = format!(
            "\n### Добавлено\n\n- `/changelog` & <b>\n- {long}\n\n- третий\n- четвертый\n- пятый\n- шестой\nПросто строка.\n\n\n[1.0.0]: https://example.com\n"
        );
        let mut reply = String::new();
        append_release_notes(&mut reply, &notes);
        assert_eq!(
            reply,
            format!(
                "<b>Добавлено</b>\n\n• <code>/changelog</code> &amp; &lt;b&gt;\n• {}\n\n• третий\n• четвертый\n• пятый\n• шестой\nПросто строка.\n\n",
                long.trim_end()
            )
        );
        assert!(!reply.contains('…'));
    }

    #[test]
    fn current_and_recent_changelog_entries_have_clean_user_notes() {
        let current = env!("CARGO_PKG_VERSION");
        let mut checked_current = false;
        for (version, notes) in releases().take(3) {
            let user = extract_user_notes(notes)
                .unwrap_or_else(|| panic!("release v{version} must have `### Для пользователей`"));
            let non_empty: Vec<&str> = user
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            for line in &non_empty {
                assert!(
                    line.starts_with("- "),
                    "v{version} user notes must use `- ` bullets only: {line}"
                );
            }
            let bullets: Vec<&str> = non_empty
                .into_iter()
                .filter_map(|line| line.strip_prefix("- "))
                .collect();
            assert!(
                (1..=6).contains(&bullets.len()),
                "v{version} user notes should have 1..=6 bullets"
            );
            for bullet in bullets {
                assert!(
                    bullet.chars().count() <= 180,
                    "v{version} user bullet too long: {bullet}"
                );
                assert!(
                    !bullet.contains('`'),
                    "v{version} user bullet should avoid backticks so Telegram commands stay clickable: {bullet}"
                );
                assert!(
                    !bullet.contains("]("),
                    "v{version} user bullet should not contain raw markdown links: {bullet}"
                );
                assert!(
                    !bullet.contains(['ё', 'Ё', '—']),
                    "v{version} user bullet violates Russian typography rules: {bullet}"
                );
            }
            if version == current {
                checked_current = true;
            }
        }
        assert!(
            checked_current,
            "CHANGELOG.md must contain an entry for CARGO_PKG_VERSION {current}"
        );

        let reply = changelog_reply();
        assert!(reply.contains(&format!("<b>v{current}</b>")));
        assert!(
            !reply.contains('`'),
            "raw backtick leaked into /changelog: {reply}"
        );
        assert!(
            !reply.contains("]("),
            "raw markdown link leaked into /changelog: {reply}"
        );
    }
}
