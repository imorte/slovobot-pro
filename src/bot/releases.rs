use std::time::Duration;

use sqlx::PgPool;
use teloxide::RequestError;
use teloxide::types::{ChatId, MessageId};
use tracing::warn;

use crate::bot::handlers::handle_chat_migration;
use crate::bot::telegram::send_content_html;
use crate::bot::{AppBot, AppState};
use crate::error::{AppError, AppResult};
use crate::features::text::{escape_html, plural_ru};

const CHANGELOG: &str = include_str!("../../CHANGELOG.md");
const CHANGELOG_LINK: &str = "<a href=\"https://github.com/websanya/slovobot-pro/blob/main/CHANGELOG.md\">Полный список изменений</a>";
const USER_NOTES_HEADING: &str = "### Для пользователей";
const TECH_NOTES_HEADING: &str = "### Технические изменения";
const SHADOW_MARKER: &str = "<!-- shadow -->";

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

/// Parses `## [x.y.z]` release entries (newest first) out of a changelog document.
/// Split out of `releases()` so rendering and announcement planning logic can be
/// unit-tested on fixture strings.
fn parse_releases_from(src: &str) -> impl Iterator<Item = (&str, &str)> {
    src.split("\n## [").skip(1).filter_map(|section| {
        let (heading, notes) = section.split_once('\n')?;
        let (version, _) = heading.split_once(']')?;
        version_parts(version)?;
        Some((version, notes))
    })
}

fn releases() -> impl Iterator<Item = (&'static str, &'static str)> {
    parse_releases_from(CHANGELOG)
}

/// A shadow release is a technical-only drop marked with `<!-- shadow -->` before the first
/// `### ` heading. Shadow releases carry no user-facing notes and are never announced on
/// their own: `/changelog` folds the leading ones into a compact technical block, and
/// `announce_releases` counts them into the next public release.
fn is_shadow_release(notes: &str) -> bool {
    for line in notes.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("### ") {
            return false;
        }
        if trimmed == SHADOW_MARKER {
            return true;
        }
    }
    false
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

/// Extracts the subsection under `heading` from a release entry: everything from the end
/// of the `### heading` line up to (but excluding) the next `### ` heading. Used for both
/// `### Для пользователей` and `### Технические изменения`.
fn extract_section<'a>(notes: &'a str, heading: &str) -> Option<&'a str> {
    let mut in_section = false;
    let mut start = None;
    let mut offset = 0usize;
    for line in notes.split_inclusive('\n') {
        let trimmed = line.trim();
        if !in_section {
            if trimmed == heading {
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

/// Extract the dedicated `### Для пользователей` subsection if present in a release entry.
fn extract_user_notes(notes: &str) -> Option<&str> {
    extract_section(notes, USER_NOTES_HEADING)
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

/// Renders the `/changelog` answer for a changelog document: the leading shadow releases
/// (everything before the first public release, newest first) collapse into one compact
/// technical block, followed by the two most recent public releases rendered as usual.
fn render_changelog(src: &str, current: Option<[i32; 3]>) -> String {
    let mut leading_shadows: Vec<(&str, &str)> = Vec::new();
    let mut publics: Vec<(&str, &str)> = Vec::new();
    for (version, notes) in parse_releases_from(src).filter(|(label, _)| {
        current
            .zip(version_parts(label))
            .is_none_or(|(cur, ver)| ver <= cur)
    }) {
        if is_shadow_release(notes) {
            if publics.is_empty() {
                leading_shadows.push((version, notes));
            }
        } else if publics.len() < 2 {
            publics.push((version, notes));
        }
    }

    let mut reply = String::new();
    if !leading_shadows.is_empty() {
        let count = leading_shadows.len();
        let newest = escape_html(
            leading_shadows
                .first()
                .expect("leading shadows checked non-empty")
                .0,
        );
        let oldest = escape_html(
            leading_shadows
                .last()
                .expect("leading shadows checked non-empty")
                .0,
        );
        let header = if count == 1 {
            format!("<b>Техническое обновление v{newest}</b>\n")
        } else if count <= 3 {
            format!("<b>Технические обновления</b> (v{oldest} ... v{newest})\n")
        } else {
            format!(
                "<b>Технические обновления</b> (v{oldest} ... v{newest}, {count} {})\n",
                plural_ru(count as i64, "обновление", "обновления", "обновлений")
            )
        };
        reply.push_str(&header);
        reply.push_str("Исправления, стабильность и внутренние улучшения.\n");

        // Technical bullets: up to 3 per shadow release, 6 total, newest release first.
        let mut tech = String::new();
        let mut bullets_total = 0usize;
        for (_, notes) in &leading_shadows {
            if bullets_total >= 6 {
                break;
            }
            let source = extract_section(notes, TECH_NOTES_HEADING).unwrap_or(notes);
            for bullet in source
                .lines()
                .filter_map(|line| line.strip_prefix("- "))
                .take(3)
                .take(6 - bullets_total)
            {
                bullets_total += 1;
                tech.push_str("• ");
                push_inline(&mut tech, bullet.trim());
                tech.push('\n');
            }
        }
        if !tech.is_empty() {
            reply.push_str("<blockquote expandable>");
            reply.push_str(&tech);
            reply.push_str("</blockquote>\n");
        }
        reply.push('\n');
    }

    for (version, notes) in publics {
        reply.push_str(&format!("<b>v{}</b>\n", escape_html(version)));
        append_notes(&mut reply, notes);
    }
    reply.push_str(CHANGELOG_LINK);
    reply
}

pub fn changelog_reply() -> String {
    render_changelog(CHANGELOG, current_version().ok())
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

/// Latest public (non-shadow) release version at or below `current`, or `None` when the
/// changelog holds no public release at or below `current`.
fn latest_public_version(src: &str, current: [i32; 3]) -> Option<[i32; 3]> {
    parse_releases_from(src)
        .filter_map(|(label, notes)| version_parts(label).map(|version| (version, notes)))
        .filter(|(version, notes)| *version <= current && !is_shadow_release(notes))
        .map(|(version, _)| version)
        .max()
}

/// Number of shadow releases strictly between the chat checkpoint and the version being
/// announced: `checkpoint < shadow < version`. Shadow drops never announce on their own;
/// they are folded into the next public release post as a count.
fn count_shadow_between(shadows: &[[i32; 3]], checkpoint: &[i32], version: [i32; 3]) -> usize {
    if checkpoint.is_empty() || checkpoint == [0, 0, 0] {
        return 0;
    }
    shadows
        .iter()
        .filter(|v| v.as_slice() > checkpoint && v.as_slice() < version.as_slice())
        .count()
}

pub async fn announce_releases(bot: &AppBot, state: &AppState) -> AppResult<bool> {
    let pool = state.db.pool();
    let current = current_version()?;
    // Shadow releases never announce on their own: only chat checkpoints below the latest
    // public release have something to deliver.
    let Some(target) = latest_public_version(CHANGELOG, current) else {
        return Ok(false);
    };
    let subscribed = sqlx::query_as::<_, (i64, Vec<i32>)>(
        "SELECT chat_id, release_notification_version FROM chats
         WHERE release_notifications AND bot_status NOT IN ('left', 'kicked')
         AND release_notification_version < $1 ORDER BY chat_id",
    )
    .bind(&target[..])
    .fetch_all(pool)
    .await?;
    if subscribed.is_empty() {
        return Ok(false);
    }

    // Public releases to announce (ascending), plus every shadow version <= current for
    // counting technical drops between two public announcements.
    let mut pending: Vec<([i32; 3], &str, &str)> = Vec::new();
    let mut all_shadow_versions: Vec<[i32; 3]> = Vec::new();
    for (label, notes) in releases() {
        let Some(version) = version_parts(label) else {
            continue;
        };
        if version > current {
            continue;
        }
        if is_shadow_release(notes) {
            all_shadow_versions.push(version);
        } else {
            pending.push((version, label, notes));
        }
    }
    pending.sort_unstable_by_key(|(version, _, _)| *version);
    all_shadow_versions.sort_unstable();

    let mut needs_retry = false;
    for (chat_id, mut checkpoint) in subscribed {
        for (version, label, notes) in &pending {
            if state.shutdown.is_cancelled() {
                return Ok(false);
            }
            if &version[..] <= checkpoint.as_slice() {
                continue;
            }
            let shadow_count = count_shadow_between(&all_shadow_versions, &checkpoint, *version);
            let mut reply = format!("<b>Словобот v{label}</b>\n\n");
            append_release_notes(&mut reply, notes);
            if shadow_count > 0 {
                reply.push_str(&format!(
                    "<i>Также включено технических обновлений с прошлого выпуска: {shadow_count}.</i>\n\n"
                ));
            }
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
        CHANGELOG, CHANGELOG_LINK, TECH_NOTES_HEADING, append_notes, append_release_notes,
        changelog_reply, count_shadow_between, extract_section, extract_user_notes,
        is_shadow_release, latest_public_version, parse_releases_from, releases, render_changelog,
        version_parts,
    };

    fn fixture_shadow(version: &str, bullets: &[&str]) -> String {
        let mut entry =
            format!("\n## [{version}] - 2026-01-01\n\n<!-- shadow -->\n\n{TECH_NOTES_HEADING}\n\n");
        for bullet in bullets {
            entry.push_str("- ");
            entry.push_str(bullet);
            entry.push('\n');
        }
        entry
    }

    fn fixture_public(version: &str, bullets: &[&str]) -> String {
        let mut entry = format!("\n## [{version}] - 2026-01-01\n\n### Для пользователей\n\n");
        for bullet in bullets {
            entry.push_str("- ");
            entry.push_str(bullet);
            entry.push('\n');
        }
        entry
    }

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
    fn shadow_marker_only_counts_before_the_first_heading() {
        assert!(is_shadow_release(
            "\n<!-- shadow -->\n\n### Технические изменения\n\n- Bullet.\n"
        ));
        assert!(is_shadow_release(
            "\n  <!-- shadow -->  \n\n### Технические изменения\n\n- Bullet.\n"
        ));
        assert!(!is_shadow_release(
            "\n### Технические изменения\n\n<!-- shadow -->\n\n- Bullet.\n"
        ));
        assert!(!is_shadow_release("\n### Для пользователей\n\n- Bullet.\n"));
    }

    #[test]
    fn render_changelog_without_shadow_releases_is_unchanged() {
        let mut src = String::from("# Changelog\n");
        src.push_str(&fixture_public("1.9.9", &["Фича A."]));
        src.push_str(&fixture_public("1.9.8", &["Фича B."]));
        src.push_str(&fixture_public("1.9.7", &["Фича C."]));
        let reply = render_changelog(&src, Some([1, 9, 9]));
        let mut expected = String::new();
        expected.push_str("<b>v1.9.9</b>\n• Фича A.\n\n");
        expected.push_str("<b>v1.9.8</b>\n• Фича B.\n\n");
        expected.push_str(CHANGELOG_LINK);
        assert_eq!(reply, expected);
    }

    #[test]
    fn render_changelog_single_shadow_release_gets_a_technical_header() {
        let mut src = String::from("# Changelog\n");
        src.push_str(&fixture_shadow("1.9.12", &["Кэш ответов бота."]));
        src.push_str(&fixture_public("1.9.9", &["Фича A."]));
        src.push_str(&fixture_public("1.9.8", &["Фича B."]));
        let reply = render_changelog(&src, Some([1, 9, 12]));
        let mut expected = String::new();
        expected.push_str("<b>Техническое обновление v1.9.12</b>\n");
        expected.push_str("Исправления, стабильность и внутренние улучшения.\n");
        expected.push_str("<blockquote expandable>• Кэш ответов бота.\n</blockquote>\n\n");
        expected.push_str("<b>v1.9.9</b>\n• Фича A.\n\n");
        expected.push_str("<b>v1.9.8</b>\n• Фича B.\n\n");
        expected.push_str(CHANGELOG_LINK);
        assert_eq!(reply, expected);
    }

    #[test]
    fn render_changelog_three_shadow_releases_cap_bullets_and_keep_public_releases() {
        let mut src = String::from("# Changelog\n");
        src.push_str(&fixture_shadow(
            "1.9.12",
            &["Первый A", "Первый B", "Первый C", "Первый D"],
        ));
        src.push_str(&fixture_shadow(
            "1.9.11",
            &["Второй A", "Второй B", "Второй C", "Второй D"],
        ));
        src.push_str(&fixture_shadow(
            "1.9.10",
            &["Третий A", "Третий B", "Третий C", "Третий D"],
        ));
        src.push_str(&fixture_public("1.9.9", &["Фича A."]));
        src.push_str(&fixture_public("1.9.8", &["Фича B."]));
        let reply = render_changelog(&src, Some([1, 9, 12]));
        let mut expected = String::new();
        expected.push_str("<b>Технические обновления</b> (v1.9.10 ... v1.9.12)\n");
        expected.push_str("Исправления, стабильность и внутренние улучшения.\n");
        expected.push_str("<blockquote expandable>");
        expected.push_str("• Первый A\n• Первый B\n• Первый C\n");
        expected.push_str("• Второй A\n• Второй B\n• Второй C\n");
        expected.push_str("</blockquote>\n\n");
        expected.push_str("<b>v1.9.9</b>\n• Фича A.\n\n");
        expected.push_str("<b>v1.9.8</b>\n• Фича B.\n\n");
        expected.push_str(CHANGELOG_LINK);
        assert_eq!(reply, expected);
    }

    #[test]
    fn render_changelog_four_shadow_releases_use_the_plural_suffix() {
        let mut src = String::from("# Changelog\n");
        src.push_str(&fixture_shadow("1.9.12", &["Патч A"]));
        src.push_str(&fixture_shadow("1.9.11", &["Патч B"]));
        src.push_str(&fixture_shadow("1.9.10", &["Патч C"]));
        src.push_str(&fixture_shadow("1.9.9", &["Патч D"]));
        src.push_str(&fixture_public("1.9.8", &["Фича A."]));
        src.push_str(&fixture_public("1.9.7", &["Фича B."]));
        let reply = render_changelog(&src, Some([1, 9, 12]));
        let mut expected = String::new();
        expected.push_str("<b>Технические обновления</b> (v1.9.9 ... v1.9.12, 4 обновления)\n");
        expected.push_str("Исправления, стабильность и внутренние улучшения.\n");
        expected.push_str(
            "<blockquote expandable>• Патч A\n• Патч B\n• Патч C\n• Патч D\n</blockquote>\n\n",
        );
        expected.push_str("<b>v1.9.8</b>\n• Фича A.\n\n");
        expected.push_str("<b>v1.9.7</b>\n• Фича B.\n\n");
        expected.push_str(CHANGELOG_LINK);
        assert_eq!(reply, expected);
    }

    #[test]
    fn shadow_between_public_releases_is_ignored_in_the_top_block_and_counted() {
        let mut src = String::from("# Changelog\n");
        src.push_str(&fixture_public("1.9.10", &["Фича A."]));
        src.push_str(&fixture_shadow("1.9.9", &["Внутреннее."]));
        src.push_str(&fixture_public("1.9.8", &["Фича B."]));

        let reply = render_changelog(&src, Some([1, 9, 10]));
        assert!(reply.starts_with("<b>v1.9.10</b>\n"));
        assert!(!reply.contains("<blockquote"));
        assert!(!reply.contains("Технические обновления"));

        let shadow_versions: Vec<[i32; 3]> = parse_releases_from(&src)
            .filter(|(_, notes)| is_shadow_release(notes))
            .filter_map(|(label, _)| version_parts(label))
            .filter(|version| *version <= [1, 9, 10])
            .collect();
        assert_eq!(shadow_versions, vec![[1, 9, 9]]);
        assert_eq!(
            count_shadow_between(&shadow_versions, &[1, 9, 7], [1, 9, 10]),
            1
        );
        assert_eq!(count_shadow_between(&shadow_versions, &[], [1, 9, 10]), 0);
        assert_eq!(
            count_shadow_between(&shadow_versions, &[0, 0, 0], [1, 9, 10]),
            0
        );
        assert_eq!(
            count_shadow_between(&shadow_versions, &[1, 9, 9], [1, 9, 10]),
            0
        );
        assert_eq!(
            count_shadow_between(&shadow_versions, &[1, 9, 7], [1, 9, 9]),
            0
        );
    }

    #[test]
    fn shadow_marker_after_a_heading_does_not_make_a_release_shadow() {
        let src = "# Changelog\n\n## [1.9.12] - 2026-01-01\n\n### Технические изменения\n\n- Внутреннее.\n\n<!-- shadow -->\n\n### Для пользователей\n\n- Фича A.\n";
        let (version, notes) = parse_releases_from(src).next().expect("one entry");
        assert_eq!(version, "1.9.12");
        assert!(!is_shadow_release(notes));
        assert!(extract_user_notes(notes).is_some());

        let reply = render_changelog(src, Some([1, 9, 12]));
        assert!(reply.starts_with("<b>v1.9.12</b>\n"));
        assert!(!reply.contains("Техническое обновление"));
        assert!(!reply.contains("<blockquote"));
        assert!(!reply.contains("Внутреннее"));
    }

    #[test]
    fn latest_public_version_picks_the_latest_non_shadow_at_or_below_current() {
        let mut src = String::from("# Changelog\n");
        src.push_str(&fixture_shadow("1.9.12", &["Внутреннее."]));
        src.push_str(&fixture_public("1.9.11", &["Фича A."]));
        src.push_str(&fixture_shadow("1.9.10", &["Внутреннее."]));
        src.push_str(&fixture_public("1.9.9", &["Фича B."]));

        assert_eq!(latest_public_version(&src, [1, 9, 12]), Some([1, 9, 11]));
        assert_eq!(latest_public_version(&src, [1, 9, 11]), Some([1, 9, 11]));
        assert_eq!(latest_public_version(&src, [1, 9, 10]), Some([1, 9, 9]));
        assert_eq!(latest_public_version(&src, [1, 9, 9]), Some([1, 9, 9]));
        assert_eq!(latest_public_version(&src, [1, 9, 8]), None);
    }

    #[test]
    fn current_and_recent_changelog_entries_have_clean_user_notes() {
        let current = env!("CARGO_PKG_VERSION");
        let current_parsed = version_parts(current).unwrap();
        let mut checked_current = false;
        let mut current_is_shadow = false;
        for (version, notes) in releases().take(3) {
            if version == current {
                checked_current = true;
                current_is_shadow = is_shadow_release(notes);
            }
            if is_shadow_release(notes) {
                assert!(
                    extract_user_notes(notes).is_none(),
                    "shadow release v{version} must not have `### Для пользователей`"
                );
                let tech = extract_section(notes, TECH_NOTES_HEADING).unwrap_or_else(|| {
                    panic!("shadow release v{version} must have `{TECH_NOTES_HEADING}`")
                });
                let bullets: Vec<&str> = tech
                    .lines()
                    .filter_map(|line| line.strip_prefix("- "))
                    .collect();
                assert!(
                    !bullets.is_empty(),
                    "shadow release v{version} must have at least one tech bullet"
                );
            } else {
                let user = extract_user_notes(notes).unwrap_or_else(|| {
                    panic!("release v{version} must have `### Для пользователей`")
                });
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
            }
        }
        assert!(
            checked_current,
            "CHANGELOG.md must contain an entry for CARGO_PKG_VERSION {current}"
        );

        let latest_public = latest_public_version(CHANGELOG, current_parsed)
            .expect("CHANGELOG must contain a public release at or below the current version");
        let latest_label = releases()
            .find(|(label, _)| version_parts(label) == Some(latest_public))
            .map(|(label, _)| label)
            .expect("the latest public version must have a CHANGELOG entry");

        let reply = changelog_reply();
        assert!(reply.contains(&format!("<b>v{latest_label}</b>")));
        if current_is_shadow {
            assert!(
                reply.contains(&format!("v{current}</b>"))
                    || reply.contains(&format!("v{current})"))
                    || reply.contains(&format!("v{current},")),
                "shadow current release v{current} must appear in the technical block"
            );
        }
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
