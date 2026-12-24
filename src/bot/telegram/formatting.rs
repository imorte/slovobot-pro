#[allow(unused_imports)]
use super::*;

/// Default thresholds for collapsing long jokes into `<blockquote expandable>`.
pub const DEFAULT_EXPANDABLE_HTML_MAX_CHARS: usize = 800;
pub const DEFAULT_EXPANDABLE_HTML_MAX_LINES: usize = 15;
pub const INTERACTIVE_PANEL_MIN_CLEANUP_SECS: u64 = 120;
/// Default auto-cleanup TTL (7 minutes) for content replies to group commands.
pub const CONTENT_AUTO_CLEANUP_SECS: u64 = 420;
/// Auto-cleanup TTL (1 hour) for evening daily summary digests in group chats.
pub const DAILY_SUMMARY_AUTO_CLEANUP_SECS: u64 = 3600;
/// Delay (20 seconds) AFTER a bot reply is deleted before deleting the trigger command.
pub const TRIGGER_CLEANUP_DELAY_SECS: i32 = 20;
const EXPANDABLE_BLOCKQUOTE_OPEN: &str = "<blockquote expandable>";
const EXPANDABLE_BLOCKQUOTE_CLOSE: &str = "</blockquote>";
const EXPANDABLE_WRAPPER_UTF16: usize =
    EXPANDABLE_BLOCKQUOTE_OPEN.len() + EXPANDABLE_BLOCKQUOTE_CLOSE.len();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollapseThresholds {
    pub max_chars: usize,
    pub max_lines: usize,
}

impl Default for CollapseThresholds {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_EXPANDABLE_HTML_MAX_CHARS,
            max_lines: DEFAULT_EXPANDABLE_HTML_MAX_LINES,
        }
    }
}

/// Send an HTML text message preserving Telegram Forum `message_thread_id`,
/// splitting cleanly on line boundaries when exceeding Telegram's 4096-char limit,
/// and retrying without thread_id if Telegram rejects General topic thread_id == 1.
pub async fn send_html(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
) -> AppResult<Message> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_html_chunks(bot, metrics, chat_id, thread_id, reply_to, &chunks).await
}

/// Like [`send_html`] for long jokes:
/// collapses it into `<blockquote expandable>` above the thresholds and prepends
/// `<b>{title}:</b>` when the message does not already start with its own single-line
/// `<b>...</b>` heading. Short messages are sent unchanged without the title.
#[allow(clippy::too_many_arguments)]
pub async fn send_html_with_collapse_title(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    collapse_title: Option<&str>,
    thresholds: CollapseThresholds,
) -> AppResult<Message> {
    let chunks = format_telegram_html_chunks_with_thresholds(
        html,
        collapse_title,
        MAX_TELEGRAM_HTML_UTF16,
        thresholds,
    );
    send_html_chunks(bot, metrics, chat_id, thread_id, reply_to, &chunks).await
}

async fn send_html_chunks(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    chunks: &[String],
) -> AppResult<Message> {
    let mut last_msg = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        let r_to = if idx == 0 { reply_to } else { None };
        let msg = send_html_single(bot, metrics, chat_id, thread_id, r_to, chunk, true).await?;
        last_msg = Some(msg);
    }
    Ok(last_msg.expect("HTML splitting always yields at least 1 chunk"))
}

pub(super) async fn send_html_single(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    allow_topic_fallback: bool,
) -> AppResult<Message> {
    send_html_single_with_markup(
        bot,
        metrics,
        chat_id,
        thread_id,
        reply_to,
        html,
        None,
        allow_topic_fallback,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_html_single_with_markup(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    reply_markup: Option<InlineKeyboardMarkup>,
    allow_topic_fallback: bool,
) -> AppResult<Message> {
    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };

    let build = |tid: Option<ThreadId>, kb: Option<InlineKeyboardMarkup>| {
        let mut req = bot
            .send_message(chat_id, html)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview.clone());
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        if let Some(r) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(r).allow_sending_without_reply());
        }
        if let Some(m) = kb {
            req = req.reply_markup(m);
        }
        req
    };

    let started = std::time::Instant::now();
    let result = match build(thread_id, reply_markup.clone()).await {
        Ok(m) => Ok(m),
        Err(err)
            if thread_id.is_some_and(|id| allow_topic_fallback || id.0.0 == 1)
                && is_thread_not_found(&err) =>
        {
            metrics.record_telegram_error(&err);
            debug!(error = %err, "retrying send_message without message_thread_id");
            Ok(build(None, reply_markup).await?)
        }
        Err(err) => Err(err.into()),
    };
    metrics.record_telegram_send_duration_ms(started.elapsed().as_millis() as u64);
    result
}

fn visible_html_stats(html: &str) -> (usize, usize) {
    let trimmed = html.trim_matches('\n');
    if trimmed.is_empty() {
        return (0, 0);
    }

    let mut chars = 0usize;
    let mut lines = 1usize;
    let mut iter = trimmed.chars();
    while let Some(ch) = iter.next() {
        match ch {
            '<' => {
                for tag_ch in iter.by_ref() {
                    if tag_ch == '>' {
                        break;
                    }
                }
            }
            '&' => {
                let mut lookahead = iter.clone();
                let mut closed = false;
                for (entity_len, entity_ch) in lookahead.by_ref().enumerate() {
                    if entity_ch == ';' && entity_len > 0 {
                        closed = true;
                        break;
                    }
                    if !(entity_ch.is_ascii_alphanumeric() || entity_ch == '#') || entity_len >= 10
                    {
                        break;
                    }
                }
                if closed {
                    iter = lookahead;
                }
                chars += 1;
            }
            '\n' => {
                lines += 1;
                chars += 1;
            }
            _ => {
                chars += 1;
            }
        }
    }
    (chars, lines)
}

fn has_block_tag(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("<blockquote") || lower.contains("<pre")
}

fn should_collapse_html(html: &str, thresholds: CollapseThresholds) -> bool {
    if has_block_tag(html) || (thresholds.max_chars == 0 && thresholds.max_lines == 0) {
        return false;
    }
    let (chars, lines) = visible_html_stats(html);
    (thresholds.max_chars > 0 && chars > thresholds.max_chars)
        || (thresholds.max_lines > 0 && lines > thresholds.max_lines)
}

fn split_leading_bold_header(html: &str) -> Option<(&str, &str)> {
    let (header, rest) = html.split_once("\n\n")?;
    let header = header.trim_matches('\n');
    let body = rest.trim_matches('\n');
    if body.is_empty()
        || header.contains('\n')
        || !header.starts_with("<b>")
        || !header.ends_with("</b>")
        || header.matches("<b>").count() != 1
        || header.matches("</b>").count() != 1
    {
        return None;
    }
    Some((header, body))
}

/// Format an HTML message for Telegram using default collapse thresholds (`800` chars / `15` lines).
pub fn format_telegram_html_chunks(html: &str, max_utf16: usize) -> Vec<String> {
    format_telegram_html_chunks_with_thresholds(
        html,
        None,
        max_utf16,
        CollapseThresholds::default(),
    )
}

/// Like [`format_telegram_html_chunks`], but when the message is collapsed and does not already
/// have a leading `<b>...</b>` heading, places `<b>{collapse_title}:</b>` above the quote.
pub fn format_telegram_html_chunks_with_title(
    html: &str,
    collapse_title: Option<&str>,
    max_utf16: usize,
) -> Vec<String> {
    format_telegram_html_chunks_with_thresholds(
        html,
        collapse_title,
        max_utf16,
        CollapseThresholds::default(),
    )
}

pub fn format_telegram_html_chunks_with_thresholds(
    html: &str,
    collapse_title: Option<&str>,
    max_utf16: usize,
    thresholds: CollapseThresholds,
) -> Vec<String> {
    let max_utf16 = max_utf16.max(64);
    if !should_collapse_html(html, thresholds) || max_utf16 <= EXPANDABLE_WRAPPER_UTF16 + 16 {
        return split_telegram_html(html, max_utf16);
    }

    let headed = if let Some((header, body)) = split_leading_bold_header(html) {
        Some((std::borrow::Cow::Borrowed(header), body))
    } else {
        collapse_title
            .map(|t| t.trim().trim_end_matches(':').trim_end())
            .filter(|t| !t.is_empty())
            .map(|title| {
                (
                    std::borrow::Cow::Owned(format!("<b>{}:</b>", escape_html(title))),
                    html.trim_matches('\n'),
                )
            })
    };

    if let Some((header, body)) = headed {
        let header_prefix_u16 = header.encode_utf16().count() + 1;
        let chunk_budget = max_utf16.saturating_sub(EXPANDABLE_WRAPPER_UTF16 + header_prefix_u16);
        if chunk_budget >= 64 {
            return split_telegram_html(body, chunk_budget)
                .into_iter()
                .enumerate()
                .map(|(idx, chunk)| {
                    let trimmed = chunk.trim_matches('\n');
                    let wrapped = if trimmed.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "{EXPANDABLE_BLOCKQUOTE_OPEN}{trimmed}{EXPANDABLE_BLOCKQUOTE_CLOSE}"
                        )
                    };
                    if idx == 0 {
                        format!("{header}\n{wrapped}")
                    } else {
                        wrapped
                    }
                })
                .filter(|chunk| !chunk.is_empty())
                .collect();
        }
    }

    let trimmed_all = html.trim_matches('\n');
    let chunk_budget = max_utf16 - EXPANDABLE_WRAPPER_UTF16;
    split_telegram_html(trimmed_all, chunk_budget)
        .into_iter()
        .filter_map(|chunk| {
            let trimmed = chunk.trim_matches('\n');
            if trimmed.is_empty() {
                None
            } else {
                Some(format!(
                    "{EXPANDABLE_BLOCKQUOTE_OPEN}{trimmed}{EXPANDABLE_BLOCKQUOTE_CLOSE}"
                ))
            }
        })
        .collect()
}

/// Split an HTML message into chunks whose UTF-16 length does not exceed `max_utf16`,
/// preferring newline boundaries so inline HTML tags stay balanced.
pub fn split_telegram_html(html: &str, max_utf16: usize) -> Vec<String> {
    let max_utf16 = max_utf16.max(64);
    // UTF-16 length is always <= UTF-8 byte length, so short messages skip scanning altogether.
    if html.len() <= max_utf16 || html.encode_utf16().count() <= max_utf16 {
        return vec![html.to_owned()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_u16 = 0usize;

    for line in html.split('\n') {
        let line_u16 = line.encode_utf16().count();
        let sep_u16 = usize::from(!current.is_empty());

        if current_u16 + sep_u16 + line_u16 <= max_utf16 {
            if !current.is_empty() {
                current.push('\n');
                current_u16 += 1;
            }
            current.push_str(line);
            current_u16 += line_u16;
            continue;
        }

        if !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_u16 = 0;
        }

        if line_u16 <= max_utf16 {
            current.push_str(line);
            current_u16 = line_u16;
        } else {
            // Single oversized line: split on char boundaries while avoiding breaking inside `<...>` tags.
            let mut in_tag = false;
            for ch in line.chars() {
                let ch_u16 = ch.len_utf16();
                if ch == '<' {
                    in_tag = true;
                }
                if !in_tag && current_u16 + ch_u16 > max_utf16 && !current.is_empty() {
                    chunks.push(std::mem::take(&mut current));
                    current_u16 = 0;
                }
                current.push(ch);
                current_u16 += ch_u16;
                if ch == '>' {
                    in_tag = false;
                }
            }
        }
    }

    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}
