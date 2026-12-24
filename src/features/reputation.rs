use rand::RngExt;
use unicode_segmentation::UnicodeSegmentation;

use crate::db::rep::{ChatRepTriggers, RatingEntry, RepChangeOutcome, TriggerEditOp};
use crate::features::text::{escape_html, format_ru_duration_accusative, plural_ru};

/// Match a reply message text against an explicit `N/10` rating (`1 <= |N| <= 10`, capped by
/// `max_delta`) or configured +/- words & emojis. A bare integer is ordinary chat text.
pub fn match_rep_trigger(
    text: &str,
    triggers: &ChatRepTriggers,
    max_delta: i32,
) -> Option<(i32, String)> {
    match_rep_trigger_with(text, triggers, max_delta, || {
        rand::rng().random_range(0..2) == 0
    })
}

fn match_rep_trigger_with(
    text: &str,
    triggers: &ChatRepTriggers,
    max_delta: i32,
    choose_positive: impl FnOnce() -> bool,
) -> Option<(i32, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Explicit multi-point ratings: `3/10`, `-3/10`, `+3`, `-3` (`1 <= |N| <= max_delta`).
    // Bare unsigned integers like `5` remain ordinary chat text.
    let explicit = trimmed
        .strip_suffix("/10")
        .and_then(|points| {
            points
                .parse::<i32>()
                .ok()
                .filter(|n| (1..=10).contains(&n.unsigned_abs()))
        })
        .or_else(|| {
            let signed = trimmed.starts_with('+') || trimmed.starts_with('-');
            if !signed || trimmed.len() < 2 {
                return None;
            }
            trimmed
                .parse::<i32>()
                .ok()
                .filter(|n| (1..=10).contains(&n.unsigned_abs()))
        });
    if let Some(value) = explicit.filter(|n| n.unsigned_abs() <= max_delta.unsigned_abs()) {
        return Some((value, trimmed.to_owned()));
    }

    let norm = normalize_trigger_word(trimmed);
    let positive = find_trigger(trimmed, &norm, &triggers.pos_emojis, &triggers.pos_words);
    let negative = find_trigger(trimmed, &norm, &triggers.neg_emojis, &triggers.neg_words);
    match (positive, negative) {
        (Some(pos), Some(neg)) => {
            let (delta, trigger) = if choose_positive() {
                (1, pos)
            } else {
                (-1, neg)
            };
            Some((delta, trigger.to_owned()))
        }
        (Some(pos), None) => Some((1, pos.to_owned())),
        (None, Some(neg)) => Some((-1, neg.to_owned())),
        (None, None) => None,
    }
}

fn emoji_eq(a: &str, b: &str) -> bool {
    a.chars()
        .filter(|&ch| ch != '\u{FE0F}')
        .eq(b.chars().filter(|&ch| ch != '\u{FE0F}'))
}

/// Match a native Telegram reaction against this chat’s configured emoji only.
pub fn match_rep_emoji<'a>(emoji: &str, triggers: &'a ChatRepTriggers) -> Option<(i32, &'a str)> {
    let find = |items: &'a [String]| {
        items
            .iter()
            .find(|item| emoji_eq(item, emoji))
            .map(String::as_str)
    };
    match (find(&triggers.pos_emojis), find(&triggers.neg_emojis)) {
        (Some(pos), Some(neg)) => Some(if rand::rng().random_range(0..2) == 0 {
            (1, pos)
        } else {
            (-1, neg)
        }),
        (Some(pos), None) => Some((1, pos)),
        (None, Some(neg)) => Some((-1, neg)),
        (None, None) => None,
    }
}

fn find_trigger<'a>(
    text: &str,
    normalized: &str,
    emojis: &'a [String],
    words: &'a [String],
) -> Option<&'a str> {
    emojis
        .iter()
        .find(|emoji| emoji_eq(emoji, text))
        .or_else(|| {
            words
                .iter()
                .find(|word| !normalized.is_empty() && normalize_trigger_word(word) == normalized)
        })
        .map(String::as_str)
}

fn normalize_trigger_word(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed == "+" || trimmed == "-" {
        return trimmed.to_owned();
    }
    trimmed
        .trim_end_matches(['.', '!', '?', ',', ';'])
        .trim()
        .to_lowercase()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RatingCommandsAction {
    Show,
    Edit {
        is_emoji: bool,
        delta: i32,
        op: TriggerEditOp,
        items: Vec<String>,
    },
    Reset {
        delta: Option<i32>,
    },
    InvalidUsage,
}

/// Parse `/rating_commands` arguments matching @Slov0bot syntax:
/// - `/rating_commands`
/// - `/rating_commands +|- set|add|remove слово, другое слово`
/// - `/rating_commands add|set|remove +|- слово, другое слово` (also accepted for convenience!)
/// - `/rating_commands emoji +|- set|add|remove 👍, 🔥`
/// - `/rating_commands reset [+|-]`
pub fn parse_rating_commands_args(args: &str) -> RatingCommandsAction {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return RatingCommandsAction::Show;
    }

    let mut tokens = trimmed.split_whitespace();
    let Some(first) = tokens.next() else {
        return RatingCommandsAction::Show;
    };

    if first.eq_ignore_ascii_case("reset") {
        let delta = match tokens.next() {
            None => None,
            Some("+") => Some(1),
            Some("-" | "−") => Some(-1),
            Some(_) => return RatingCommandsAction::InvalidUsage,
        };
        return RatingCommandsAction::Reset { delta };
    }

    let (is_emoji, rest_first) = if first.eq_ignore_ascii_case("emoji") {
        let Some(next) = tokens.next() else {
            return RatingCommandsAction::InvalidUsage;
        };
        (true, next)
    } else {
        (false, first)
    };

    let Some(second) = tokens.next() else {
        return RatingCommandsAction::InvalidUsage;
    };

    // Support both `<+|-> <set|add|remove>` and `<set|add|remove> <+|->`
    let (delta, op) = if let (Some(d), Some(o)) = (parse_sign(rest_first), parse_op(second)) {
        (d, o)
    } else if let (Some(o), Some(d)) = (parse_op(rest_first), parse_sign(second)) {
        (d, o)
    } else {
        return RatingCommandsAction::InvalidUsage;
    };

    let remaining: String = tokens.collect::<Vec<_>>().join(" ");
    let items: Vec<String> = if is_emoji {
        parse_emoji_items(&remaining)
    } else {
        remaining
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    };

    if items.is_empty() {
        return RatingCommandsAction::InvalidUsage;
    }

    RatingCommandsAction::Edit {
        is_emoji,
        delta,
        op,
        items,
    }
}

fn is_emoji_grapheme(g: &str) -> bool {
    if g.is_empty()
        || g.chars()
            .any(|ch| ch.is_alphabetic() || ch.is_ascii_punctuation())
    {
        return false;
    }
    if g.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    true
}

fn parse_emoji_items(input: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for segment in input.split([',', ';']) {
        for piece in segment.split_whitespace() {
            for grapheme in piece.graphemes(true) {
                let g = grapheme.trim();
                if !is_emoji_grapheme(g) {
                    return Vec::new();
                }
                if !items.iter().any(|existing| emoji_eq(existing, g)) {
                    items.push(g.to_owned());
                }
            }
        }
    }
    items
}

fn parse_sign(s: &str) -> Option<i32> {
    match s {
        "+" => Some(1),
        "-" | "−" => Some(-1),
        _ => None,
    }
}

fn parse_op(s: &str) -> Option<TriggerEditOp> {
    match s.to_lowercase().as_str() {
        "set" => Some(TriggerEditOp::Set),
        "add" => Some(TriggerEditOp::Add),
        "remove" | "del" | "rm" => Some(TriggerEditOp::Remove),
        _ => None,
    }
}

pub fn format_triggers_message(triggers: &ChatRepTriggers, updated_banner: bool) -> String {
    let display = |items: &[String]| {
        if items.is_empty() {
            "нет".to_owned()
        } else {
            items
                .iter()
                .map(|s| escape_html(s))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    let prefix = if updated_banner {
        "Настройки рейтинга обновлены.\n\n"
    } else {
        ""
    };
    format!(
        "{prefix}<b>Слова и эмодзи рейтинга</b>\n\n\
         <b>За плюс (+)</b>\n\
         Слова: {}\n\
         Эмодзи: {}\n\n\
         <b>За минус (-)</b>\n\
         Слова: {}\n\
         Эмодзи: {}\n\n\
         <b>Управление (админ)</b>\n\
         Добавить: <code>/rating_commands + add база, топ</code>\n\
         Убрать: <code>/rating_commands - remove кринж</code>\n\
         Заменить список: <code>/rating_commands + set спасибо</code>\n\
         Для эмодзи добавьте <code>emoji</code>: <code>/rating_commands emoji + add 🔥 ❤️</code>\n\
         Сбросить: <code>/rating_commands reset</code> (или <code>reset +</code> / <code>reset -</code>)",
        display(&triggers.pos_words),
        display(&triggers.pos_emojis),
        display(&triggers.neg_words),
        display(&triggers.neg_emojis),
    )
}

/// One applied vote inside a [`RatingNotice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatingVote {
    pub giver: String,
    pub giver_balance: i64,
    pub delta: i32,
    pub self_cost: i32,
}

/// Every applied vote for one rated message, shown above a single quote of that message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatingNotice {
    pub rated_id: i32,
    pub target: String,
    /// Balance after the latest vote.
    pub target_balance: i64,
    pub votes: Vec<RatingVote>,
    /// Ready HTML with the quote and link, starting with a line break unless empty.
    pub context_html: String,
}

impl RatingNotice {
    /// Voters who gave the same score share one sentence; other scores get their own.
    pub fn to_html(&self) -> String {
        let mut groups: Vec<Vec<&RatingVote>> = Vec::new();
        for vote in &self.votes {
            match groups.iter_mut().find(|g| g[0].delta == vote.delta) {
                Some(group) => group.push(vote),
                None => groups.push(vec![vote]),
            }
        }
        let sentences: Vec<String> = groups.iter().map(|g| self.format_group(g)).collect();
        format!("{}{}", sentences.join("\n"), self.context_html)
    }

    fn format_group(&self, votes: &[&RatingVote]) -> String {
        let RatingVote {
            giver_balance,
            delta,
            self_cost,
            ..
        } = votes[0];
        let several = votes.len() > 1;
        let names: Vec<String> = votes
            .iter()
            .map(|v| format!("{} ({})", escape_html(&v.giver), v.giver_balance))
            .collect();
        let givers = match names.split_last() {
            Some((last, rest)) if several => format!("{} и {last}", rest.join(", ")),
            _ => names.concat(),
        };
        let raised = if several {
            "повысили"
        } else {
            "повысил"
        };
        let target = escape_html(&self.target);
        let target_balance = self.target_balance;
        if *delta == 1 {
            return format!("{givers} {raised} репутацию {target} ({target_balance})");
        }
        let points = i64::from(delta.unsigned_abs());
        // "сняли по 1 очку" takes the dative.
        let one = if several && *delta < 0 {
            "очку"
        } else {
            "очко"
        };
        let unit = plural_ru(points, one, "очка", "очков");
        let mut text = if *delta > 0 {
            let each = if several { " каждый" } else { "" };
            format!(
                "{givers} {raised} репутацию «{target}» ({target_balance}) на {points} {unit}{each}."
            )
        } else {
            let took = if several {
                "сняли по"
            } else {
                "снял"
            };
            format!("{givers} {took} {points} {unit} у «{target}» ({target_balance}).")
        };
        if *self_cost > 0 {
            let unit = plural_ru(i64::from(*self_cost), "очко", "очка", "очков");
            text.push_str(&if several {
                format!(" Списано по {self_cost} {unit}.")
            } else {
                format!(" Списано {self_cost} {unit}, осталось {giver_balance}.")
            });
        }
        text
    }
}

/// Explain why a vote was not counted. Applied votes are shown by [`RatingNotice`].
pub fn format_rep_rejection(target_label: &str, outcome: &RepChangeOutcome) -> Option<String> {
    match outcome {
        RepChangeOutcome::Ignored | RepChangeOutcome::Applied { .. } => None,
        RepChangeOutcome::TargetBelowZero { target_balance } => {
            let target = escape_html(target_label);
            if *target_balance <= 0 {
                Some(format!("У {target} уже 0 репутации, ниже некуда."))
            } else {
                let unit = plural_ru(*target_balance, "очко", "очка", "очков");
                Some(format!(
                    "У {target} только {target_balance} {unit}, в минус увести нельзя."
                ))
            }
        }
        RepChangeOutcome::Cooldown { remaining_secs } => Some(format!(
            "Следующая оценка через {}.",
            format_ru_duration_accusative(*remaining_secs)
        )),
        RepChangeOutcome::InsufficientSelfBalance {
            giver_balance,
            required,
        } => {
            let unit = plural_ru(i64::from(*required), "очко", "очка", "очков");
            Some(format!(
                "На эту оценку нужно {required} {unit}. У вас {giver_balance}."
            ))
        }
        RepChangeOutcome::AlreadyVoted => Some("Вы уже оценивали это сообщение.".to_owned()),
    }
}

pub fn format_leaderboard(chat_title: &str, entries: &[RatingEntry]) -> String {
    if entries.is_empty() {
        return "Рейтинг пока пуст. Ответьте «+» или оценкой вроде <code>3/10</code> на любое сообщение в чате.".to_owned();
    }
    let mut out = format!("<b>Рейтинг {}</b>\n\n", escape_html(chat_title));
    for (idx, e) in entries.iter().enumerate() {
        out.push_str(&format!(
            "{}. {}: {}\n",
            idx + 1,
            escape_html(&e.display_name()),
            e.balance
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_triggers() -> ChatRepTriggers {
        ChatRepTriggers {
            pos_words: vec!["+".into(), "база".into(), "мое почтение".into()],
            neg_words: vec!["-".into(), "кринж".into(), "баян".into()],
            pos_emojis: vec!["👍".into(), "🔥".into()],
            neg_emojis: vec!["👎".into(), "🤮".into()],
        }
    }

    #[test]
    fn matches_numbers_words_and_emojis() {
        let t = sample_triggers();
        assert_eq!(match_rep_trigger("+", &t, 10).map(|x| x.0), Some(1));
        assert_eq!(match_rep_trigger("-", &t, 10).map(|x| x.0), Some(-1));
        assert_eq!(match_rep_trigger("5/10", &t, 10).map(|x| x.0), Some(5));
        assert_eq!(match_rep_trigger("+3/10", &t, 10).map(|x| x.0), Some(3));
        assert_eq!(match_rep_trigger("-10/10", &t, 10).map(|x| x.0), Some(-10));
        assert_eq!(match_rep_trigger("1/10", &t, 10).map(|x| x.0), Some(1));
        assert_eq!(match_rep_trigger("-1/10", &t, 10).map(|x| x.0), Some(-1));
        assert_eq!(match_rep_trigger("+3", &t, 10).map(|x| x.0), Some(3));
        assert_eq!(match_rep_trigger("-3", &t, 10).map(|x| x.0), Some(-3));
        assert_eq!(match_rep_trigger("+10", &t, 10).map(|x| x.0), Some(10));
        assert_eq!(match_rep_trigger("-10", &t, 10).map(|x| x.0), Some(-10));
        for ignored in [
            "5", "1", "0", "+0", "-0", "0/10", "11/10", "+11", "-11", "3/5", "3/10!",
        ] {
            assert_eq!(match_rep_trigger(ignored, &t, 10), None, "{ignored}");
        }
        assert_eq!(
            format_rep_rejection(
                "Боб",
                &RepChangeOutcome::TargetBelowZero { target_balance: 0 }
            )
            .as_deref(),
            Some("У Боб уже 0 репутации, ниже некуда.")
        );
        assert_eq!(
            format_rep_rejection(
                "Боб",
                &RepChangeOutcome::TargetBelowZero { target_balance: 2 }
            )
            .as_deref(),
            Some("У Боб только 2 очка, в минус увести нельзя.")
        );
        assert_eq!(match_rep_trigger("6/10", &t, 5), None);
        assert_eq!(match_rep_trigger("База!", &t, 10).map(|x| x.0), Some(1));
        assert_eq!(match_rep_trigger("Кринж.", &t, 10).map(|x| x.0), Some(-1));
        assert_eq!(match_rep_trigger("👍", &t, 10).map(|x| x.0), Some(1));
        assert_eq!(match_rep_trigger("🤮", &t, 10).map(|x| x.0), Some(-1));
    }

    #[test]
    fn formats_already_voted_outcome() {
        assert_eq!(
            format_rep_rejection("Боб", &RepChangeOutcome::AlreadyVoted).as_deref(),
            Some("Вы уже оценивали это сообщение.")
        );
    }

    #[test]
    fn groups_votes_for_one_message_by_score() {
        let vote = |giver: &str, giver_balance, delta, self_cost| RatingVote {
            giver: giver.into(),
            giver_balance,
            delta,
            self_cost,
        };
        let mut notice = RatingNotice {
            rated_id: 1,
            target: "Боб".into(),
            target_balance: 297,
            votes: vec![vote("Аня", 376, 1, 0), vote("Вова", 432, 1, 0)],
            context_html: "\n<blockquote>пост</blockquote>".into(),
        };
        assert_eq!(
            notice.to_html(),
            "Аня (376) и Вова (432) повысили репутацию Боб (297)\n<blockquote>пост</blockquote>"
        );

        notice.votes.extend([
            vote("Гена", 5, -1, 0),
            vote("Даша", 9, 1, 0),
            vote("Ева", 7, 3, 3),
            vote("Женя", 8, 3, 3),
            vote("Зоя", 6, -1, 0),
        ]);
        notice.target_balance = 303;
        assert_eq!(
            notice.to_html(),
            "Аня (376), Вова (432) и Даша (9) повысили репутацию Боб (303)\n\
             Гена (5) и Зоя (6) сняли по 1 очку у «Боб» (303).\n\
             Ева (7) и Женя (8) повысили репутацию «Боб» (303) на 3 очка каждый. Списано по 3 очка.\n\
             <blockquote>пост</blockquote>"
        );
    }

    #[test]
    fn matches_either_sign_when_both_are_configured() {
        let mut triggers = sample_triggers();
        triggers.neg_words.push("база".into());
        triggers.neg_emojis.push("👍".into());
        for (text, trigger) in [("База!", "база"), ("👍", "👍")] {
            assert_eq!(
                match_rep_trigger_with(text, &triggers, 10, || true),
                Some((1, trigger.into()))
            );
            assert_eq!(
                match_rep_trigger_with(text, &triggers, 10, || false),
                Some((-1, trigger.into()))
            );
        }
    }

    #[test]
    fn parses_rating_commands_both_orders() {
        assert_eq!(
            parse_rating_commands_args("+ add кайф, годно"),
            RatingCommandsAction::Edit {
                is_emoji: false,
                delta: 1,
                op: TriggerEditOp::Add,
                items: vec!["кайф".into(), "годно".into()],
            }
        );
        assert_eq!(
            parse_rating_commands_args("add - душнила"),
            RatingCommandsAction::Edit {
                is_emoji: false,
                delta: -1,
                op: TriggerEditOp::Add,
                items: vec!["душнила".into()],
            }
        );
        assert_eq!(
            parse_rating_commands_args("emoji + set 👍, 🔥"),
            RatingCommandsAction::Edit {
                is_emoji: true,
                delta: 1,
                op: TriggerEditOp::Set,
                items: vec!["👍".into(), "🔥".into()],
            }
        );
        assert_eq!(
            parse_rating_commands_args("emoji + add 👍 🔥 ❤️"),
            RatingCommandsAction::Edit {
                is_emoji: true,
                delta: 1,
                op: TriggerEditOp::Add,
                items: vec!["👍".into(), "🔥".into(), "❤️".into()],
            }
        );
        assert_eq!(
            parse_rating_commands_args("emoji + add 👍, 🔥 ❤️; 👏👍🏽🇷🇺👨‍💻 ❤"),
            RatingCommandsAction::Edit {
                is_emoji: true,
                delta: 1,
                op: TriggerEditOp::Add,
                items: vec![
                    "👍".into(),
                    "🔥".into(),
                    "❤️".into(),
                    "👏".into(),
                    "👍🏽".into(),
                    "🇷🇺".into(),
                    "👨‍💻".into(),
                ],
            }
        );
        assert_eq!(
            parse_rating_commands_args("emoji + add ok"),
            RatingCommandsAction::InvalidUsage
        );
        assert_eq!(
            parse_rating_commands_args("emoji + add 123"),
            RatingCommandsAction::InvalidUsage
        );
        assert_eq!(
            parse_rating_commands_args("reset -"),
            RatingCommandsAction::Reset { delta: Some(-1) }
        );
    }

    #[test]
    fn emoji_matching_ignores_variation_selector_in_text_and_reactions() {
        let triggers = ChatRepTriggers {
            pos_words: vec![],
            neg_words: vec![],
            pos_emojis: vec!["❤️".into()],
            neg_emojis: vec!["👎".into()],
        };
        assert_eq!(match_rep_emoji("❤", &triggers), Some((1, "❤️")));
        assert_eq!(match_rep_emoji("❤️", &triggers), Some((1, "❤️")));
        assert_eq!(
            match_rep_trigger("❤", &triggers, 10),
            Some((1, "❤️".into()))
        );
    }

    #[test]
    fn formats_triggers_message_with_escaped_html() {
        let mut t = sample_triggers();
        t.pos_words.push("<ток> & ок".into());
        t.neg_emojis.clear();
        let html = format_triggers_message(&t, true);
        assert!(html.starts_with("Настройки рейтинга обновлены."));
        assert!(html.contains("&lt;ток&gt; &amp; ок"));
        assert!(html.contains("Эмодзи: нет"));
        assert!(html.contains("<code>/rating_commands + add база, топ</code>"));
    }
}
