use crate::bot::modules::FeatureModule;
use crate::db::quotes::QuoteSettings;
use crate::render::{QuoteBackdrop, QuoteBubbleStyle};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum BotCommand {
    Start,
    Help,
    Stat,
    Me,
    Top,
    Toxic,
    Nomat,
    NofuckHardcore,
    Pardon,
    Rating,
    RatingCommands,
    RatingSwitch,
    Anek,
    AiAnek,
    Gif,
    GifOff,
    Sticker,
    Quote,
    QuoteSave,
    QuoteDelete,
    QuotePack,
    QuotePosition,
    QuoteTop,
    QuoteSettings,
    Settings,
    Changelog,
    ChangelogPost,
    ChangelogStatus,
    Cooldown,
    Privacy,
    ForgetMe,
    Pidor,
    Human,
    Reg,
    Unreg,
    DayStats,
    DaySettings,
    Cleanup,
    App,
    QuizOff,
    Tag,
    Untag,
    WordsTop,
    WordsDict,
    Taboo,
    Delete,
    Summary,
}

impl BotCommand {
    pub const ALL: [Self; 47] = [
        Self::Start,
        Self::Help,
        Self::Stat,
        Self::Me,
        Self::Top,
        Self::Toxic,
        Self::Nomat,
        Self::NofuckHardcore,
        Self::Pardon,
        Self::Rating,
        Self::RatingCommands,
        Self::RatingSwitch,
        Self::Anek,
        Self::AiAnek,
        Self::Gif,
        Self::GifOff,
        Self::Sticker,
        Self::Quote,
        Self::QuoteSave,
        Self::QuoteDelete,
        Self::QuotePack,
        Self::QuotePosition,
        Self::QuoteTop,
        Self::QuoteSettings,
        Self::Settings,
        Self::Changelog,
        Self::ChangelogPost,
        Self::ChangelogStatus,
        Self::Cooldown,
        Self::Privacy,
        Self::ForgetMe,
        Self::Pidor,
        Self::Human,
        Self::Reg,
        Self::Unreg,
        Self::DayStats,
        Self::DaySettings,
        Self::Cleanup,
        Self::App,
        Self::QuizOff,
        Self::Tag,
        Self::Untag,
        Self::WordsTop,
        Self::WordsDict,
        Self::Taboo,
        Self::Delete,
        Self::Summary,
    ];

    pub const fn feature_module(self) -> FeatureModule {
        match self {
            Self::Stat | Self::Me | Self::Top => FeatureModule::Stats,
            Self::Rating | Self::RatingCommands | Self::RatingSwitch | Self::Tag | Self::Untag => {
                FeatureModule::Reputation
            }
            Self::Quote
            | Self::QuoteTop
            | Self::QuoteSettings
            | Self::QuoteSave
            | Self::QuoteDelete
            | Self::QuotePosition
            | Self::QuotePack => FeatureModule::Quotes,
            Self::Pidor
            | Self::Human
            | Self::Reg
            | Self::Unreg
            | Self::DayStats
            | Self::DaySettings => FeatureModule::Daily,
            Self::Toxic
            | Self::Nomat
            | Self::NofuckHardcore
            | Self::Pardon
            | Self::WordsTop
            | Self::WordsDict
            | Self::Taboo => FeatureModule::Challenges,
            Self::Anek | Self::AiAnek | Self::Gif | Self::Sticker | Self::GifOff => {
                FeatureModule::Fun
            }
            Self::QuizOff => FeatureModule::MiniApp,
            Self::Start
            | Self::Help
            | Self::App
            | Self::Settings
            | Self::Privacy
            | Self::ForgetMe
            | Self::Cooldown
            | Self::Cleanup
            | Self::Delete
            | Self::Summary
            | Self::Changelog
            | Self::ChangelogStatus
            | Self::ChangelogPost => FeatureModule::Core,
        }
    }

    /// Commands whose default group entry point requires a chat administrator.
    pub const fn is_admin_only(self) -> bool {
        matches!(
            self,
            Self::Settings
                | Self::ChangelogPost
                | Self::RatingSwitch
                | Self::NofuckHardcore
                | Self::Pardon
                | Self::GifOff
                | Self::QuoteSave
                | Self::QuoteDelete
                | Self::QuotePosition
                | Self::QuotePack
                | Self::QuoteSettings
        )
    }

    pub const fn metric_name(&self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Cleanup => "cleanup",
            Self::Help => "help",
            Self::Settings => "settings",
            Self::Changelog => "changelog",
            Self::ChangelogPost => "changelog_post",
            Self::ChangelogStatus => "changelog_status",
            Self::Stat => "stat",
            Self::Me => "me",
            Self::Top => "top",
            Self::Toxic => "toxic",
            Self::Nomat => "nomat",
            Self::NofuckHardcore => "nofuck_hardcore",
            Self::Pardon => "pardon",
            Self::Rating => "rating",
            Self::RatingCommands => "rating_commands",
            Self::RatingSwitch => "rating_switch",
            Self::Anek => "anek",
            Self::AiAnek => "ia",
            Self::Gif => "gif",
            Self::GifOff => "gif_off",
            Self::Sticker => "sticker",
            Self::Quote => "q",
            Self::QuoteSave => "qs",
            Self::QuoteDelete => "qd",
            Self::QuotePack => "qpack",
            Self::QuotePosition => "qpos",
            Self::QuoteTop => "qtop",
            Self::QuoteSettings => "qsettings",
            Self::Cooldown => "cooldown",
            Self::Privacy => "privacy",
            Self::ForgetMe => "forget_me",
            Self::Pidor => "pidor",
            Self::Human => "human",
            Self::Reg => "reg",
            Self::Unreg => "unreg",
            Self::DayStats => "day_stats",
            Self::DaySettings => "day_settings",
            Self::App => "app",
            Self::QuizOff => "quiz_off",
            Self::Tag => "tag",
            Self::Untag => "untag",
            Self::WordsTop => "words_top",
            Self::WordsDict => "words_dict",
            Self::Taboo => "taboo",
            Self::Delete => "del",
            Self::Summary => "summary",
        }
    }

    /// Parse a single canonical command token (with or without leading `/`).
    pub fn parse_name(raw: &str) -> Option<Self> {
        let lower = raw.trim().trim_start_matches('/').to_lowercase();
        let kind = match lower.as_str() {
            "start" => Self::Start,
            "cleanup" => Self::Cleanup,
            "help" => Self::Help,
            "settings" => Self::Settings,
            "changelog" => Self::Changelog,
            "changelog_post" => Self::ChangelogPost,
            "changelog_status" => Self::ChangelogStatus,
            "stat" => Self::Stat,
            "me" => Self::Me,
            "top" => Self::Top,
            "toxic" => Self::Toxic,
            "nomat" => Self::Nomat,
            "nofuck_hardcore" => Self::NofuckHardcore,
            "pardon" => Self::Pardon,
            "rating" => Self::Rating,
            "rating_commands" => Self::RatingCommands,
            "rating_switch" => Self::RatingSwitch,
            "anek" => Self::Anek,
            "ia" => Self::AiAnek,
            "gif" => Self::Gif,
            "gif_off" => Self::GifOff,
            "sticker" => Self::Sticker,
            "q" => Self::Quote,
            "qs" => Self::QuoteSave,
            "qd" => Self::QuoteDelete,
            "qpack" => Self::QuotePack,
            "qpos" => Self::QuotePosition,
            "qtop" => Self::QuoteTop,
            "qsettings" => Self::QuoteSettings,
            "cooldown" => Self::Cooldown,
            "privacy" => Self::Privacy,
            "forget_me" => Self::ForgetMe,
            "pidor" => Self::Pidor,
            "human" => Self::Human,
            "reg" => Self::Reg,
            "unreg" => Self::Unreg,
            "day_stats" => Self::DayStats,
            "day_settings" => Self::DaySettings,
            "app" => Self::App,
            "quiz_off" => Self::QuizOff,
            "tag" => Self::Tag,
            "untag" => Self::Untag,
            "words_top" => Self::WordsTop,
            "words_dict" => Self::WordsDict,
            "taboo" => Self::Taboo,
            "del" => Self::Delete,
            "summary" => Self::Summary,
            _ => return None,
        };
        Some(kind)
    }

    /// Canonical cooldown bucket key.
    pub fn cooldown_key(self) -> Self {
        self
    }

    /// Whether default command cooldowns apply unless overridden in `[cooldowns.commands]`.
    pub fn has_default_cooldown(self) -> bool {
        matches!(
            self,
            Self::Help
                | Self::Settings
                | Self::Changelog
                | Self::Stat
                | Self::Me
                | Self::Top
                | Self::Toxic
                | Self::Nomat
                | Self::Rating
                | Self::RatingCommands
                | Self::Anek
                | Self::AiAnek
                | Self::Gif
                | Self::Sticker
                | Self::Quote
                | Self::QuoteTop
                | Self::Cooldown
                | Self::Pidor
                | Self::Human
                | Self::Reg
                | Self::DayStats
                | Self::DaySettings
                | Self::App
                | Self::Tag
                | Self::Untag
                | Self::WordsTop
                | Self::WordsDict
                | Self::Taboo
                | Self::Summary
        )
    }

    /// Whether admins/config may attach per-command cooldown overrides to this command.
    /// Matches exactly the commands that invoke `acquire_command_cooldown` (excluding `/cooldown`).
    pub fn supports_cooldown(self) -> bool {
        self.has_default_cooldown() && self.cooldown_key() != Self::Cooldown
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub kind: BotCommand,
    pub args: String,
}

/// Unified command parser supporting ASCII and Cyrillic (/анек, /иа) commands,
/// plus optional `@bot_username` suffix filtering.
pub fn parse_command(text: &str, bot_username: &str) -> Option<ParsedCommand> {
    let trimmed = text.trim();
    let without_slash = trimmed.strip_prefix('/')?;
    if without_slash.is_empty() {
        return None;
    }

    let mut split = without_slash.splitn(2, char::is_whitespace);
    let head = split.next()?.trim();
    let args = split.next().unwrap_or("").trim().to_owned();

    let (cmd_raw, mention) = match head.split_once('@') {
        Some((c, m)) => (c, Some(m)),
        None => (head, None),
    };

    if let Some(m) = mention
        && !bot_username.is_empty()
        && !m.eq_ignore_ascii_case(bot_username)
    {
        return None;
    }

    let kind = BotCommand::parse_name(cmd_raw)?;

    Some(ParsedCommand { kind, args })
}

/// 1-release soft deprecation hints for removed v1.4 aliases.
/// Returns `(old_command, canonical_replacement)` when the message invokes a retired alias.
pub fn deprecated_alias_redirect(
    text: &str,
    bot_username: &str,
) -> Option<(&'static str, &'static str)> {
    let trimmed = text.trim();
    let without_slash = trimmed.strip_prefix('/')?;
    if without_slash.is_empty() {
        return None;
    }
    let head = without_slash.split_whitespace().next()?;
    let (cmd_raw, mention) = match head.split_once('@') {
        Some((c, m)) => (c, Some(m)),
        None => (head, None),
    };
    if let Some(m) = mention
        && !bot_username.is_empty()
        && !m.eq_ignore_ascii_case(bot_username)
    {
        return None;
    }
    let lower = cmd_raw.to_lowercase();
    let pair = match lower.as_str() {
        "commands" => ("/commands", "/help"),
        "service" => ("/service", "/settings"),
        "about" | "welcome" | "о_боте" => ("/about", "/start"),
        "autodelete" | "очистка" => ("/autodelete", "/cleanup"),
        "nofuck_challenge" => ("/nofuck_challenge", "/nomat"),
        "nofuck_pardon" => ("/nofuck_pardon", "/pardon"),
        "gfi" => ("/gfi", "/gif new"),
        "sfi" => ("/sfi", "/sticker"),
        "sif" => ("/sif", "/sticker top"),
        "pidor_stats" => ("/pidor_stats", "/day_stats"),
        "human_stats" => ("/human_stats", "/day_stats"),
        "cd" | "кулдаун" => ("/cd", "/cooldown"),
        "anekdot" | "анек" | "анекдот" => ("/анек", "/anek"),
        "ianek" | "iianek" | "iianekdot" | "иа" | "ианек" | "иианек" | "иианекдот" => {
            ("/иа", "/ia")
        }
        "stickertop" | "top_stickers" => ("/stickertop", "/qtop"),
        "приватность" => ("/приватность", "/privacy"),
        "забыть_меня" => ("/забыть_меня", "/forget_me"),
        _ => return None,
    };
    Some(pair)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteFlagOutput {
    Sticker,
    PngDocument,
    BackdropPhoto,
    StoryPhoto,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuoteFlags {
    /// Positive => target message + below; Negative => target message + above.
    pub count: i32,
    pub include_reply: bool,
    pub include_media: bool,
    pub text_only: bool,
    pub smart_crop: bool,
    pub output_mode: QuoteFlagOutput,
    pub style: QuoteBubbleStyle,
    pub backdrop: QuoteBackdrop,
}

/// Parse `/q` command flags:
/// - `N` / `-N` (multi-message forward/backward)
/// - `r` / `reply` or `nr` / `noreply` / `no_reply`
/// - `m` / `media`
/// - `t` / `text` (text only, force disable media)
/// - `c` / `crop`
/// - `p` / `png` (transparent PNG document)
/// - `i` / `img` (photo card on decorative backdrop)
/// - `s` / `stories` (9:16 vertical Telegram Stories photo)
/// - `webp` / `sticker` (force WebP sticker)
/// - `glass` / `classic` (bubble style override)
/// - `aurora` / `mesh` / `doodle` (backdrop override)
/// - Compact combinations like `rp`, `rmc`, `is`, `nrt`
pub fn parse_quote_flags(args: &str, defaults: &QuoteSettings, max_messages: usize) -> QuoteFlags {
    let default_output = if defaults.output_format.eq_ignore_ascii_case("png") {
        QuoteFlagOutput::PngDocument
    } else if defaults.output_format.eq_ignore_ascii_case("img")
        || defaults.output_format.eq_ignore_ascii_case("image")
    {
        QuoteFlagOutput::BackdropPhoto
    } else {
        QuoteFlagOutput::Sticker
    };

    let mut flags = QuoteFlags {
        count: 1,
        include_reply: defaults.include_reply,
        include_media: defaults.include_media,
        text_only: false,
        smart_crop: defaults.smart_crop,
        output_mode: default_output,
        style: QuoteBubbleStyle::from_db(&defaults.bubble_style),
        backdrop: QuoteBackdrop::from_db(&defaults.backdrop_style),
    };

    let max_n = (max_messages as i32).max(1);

    for raw in args.split_whitespace() {
        let tok = raw.trim().to_lowercase();
        if tok.is_empty() {
            continue;
        }
        if let Ok(n) = tok.parse::<i32>()
            && n != 0
        {
            flags.count = n.clamp(-max_n, max_n);
            continue;
        }
        match tok.as_str() {
            "r" | "reply" => flags.include_reply = true,
            "nr" | "noreply" | "no_reply" => flags.include_reply = false,
            "m" | "media" => {
                flags.include_media = true;
                flags.text_only = false;
            }
            "t" | "text" => {
                flags.text_only = true;
                flags.include_media = false;
                flags.smart_crop = false;
            }
            "c" | "crop" => {
                flags.include_media = true;
                flags.text_only = false;
                flags.smart_crop = true;
            }
            "p" | "png" => flags.output_mode = QuoteFlagOutput::PngDocument,
            "i" | "img" | "image" => flags.output_mode = QuoteFlagOutput::BackdropPhoto,
            "s" | "story" | "stories" => flags.output_mode = QuoteFlagOutput::StoryPhoto,
            "webp" | "sticker" => flags.output_mode = QuoteFlagOutput::Sticker,
            "glass" => flags.style = QuoteBubbleStyle::Glass,
            "classic" => flags.style = QuoteBubbleStyle::Classic,
            "aurora" => flags.backdrop = QuoteBackdrop::Aurora,
            "mesh" => flags.backdrop = QuoteBackdrop::Mesh,
            "doodle" => flags.backdrop = QuoteBackdrop::Doodle,
            other => {
                let compact = other.strip_prefix("nr").unwrap_or(other);
                if other.len() >= 2
                    && other.len() <= 6
                    && compact
                        .chars()
                        .all(|c| matches!(c, 'r' | 'm' | 'c' | 'p' | 'i' | 't' | 's'))
                {
                    if compact.len() != other.len() {
                        flags.include_reply = false;
                    }
                    for c in compact.chars() {
                        match c {
                            'r' => flags.include_reply = true,
                            'm' => {
                                flags.include_media = true;
                                flags.text_only = false;
                            }
                            't' => {
                                flags.text_only = true;
                                flags.include_media = false;
                                flags.smart_crop = false;
                            }
                            'c' => {
                                flags.include_media = true;
                                flags.text_only = false;
                                flags.smart_crop = true;
                            }
                            'p' => flags.output_mode = QuoteFlagOutput::PngDocument,
                            'i' => flags.output_mode = QuoteFlagOutput::BackdropPhoto,
                            's' => flags.output_mode = QuoteFlagOutput::StoryPhoto,
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_commands_and_soft_deprecates_old_aliases() {
        assert_eq!(
            parse_command("/anek", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::Anek,
                args: String::new()
            })
        );
        assert_eq!(
            parse_command("/ia про Rust и кота", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::AiAnek,
                args: "про Rust и кота".into()
            })
        );
        assert_eq!(
            parse_command("/nomat", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::Nomat,
                args: String::new()
            })
        );
        assert_eq!(
            parse_command("/sticker top", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::Sticker,
                args: "top".into()
            })
        );
        assert_eq!(
            parse_command("/day_stats month", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::DayStats,
                args: "month".into()
            })
        );
        // Retired aliases return None from parse_command and soft-redirect via deprecated_alias_redirect.
        assert!(parse_command("/commands", "mybot").is_none());
        assert_eq!(
            deprecated_alias_redirect("/commands", "mybot"),
            Some(("/commands", "/help"))
        );
        assert_eq!(
            deprecated_alias_redirect("/gfi 3", "mybot"),
            Some(("/gfi", "/gif new"))
        );
        assert_eq!(
            deprecated_alias_redirect("/анек", "mybot"),
            Some(("/анек", "/anek"))
        );
        assert!(parse_command("/🔥", "mybot").is_none());
        assert!(parse_command("/hot", "mybot").is_none());
        assert!(parse_command("/rule", "mybot").is_none());
        assert!(parse_command("/rating_mute", "mybot").is_none());
        assert_eq!(
            parse_command("/stat@mybot", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::Stat,
                args: String::new()
            })
        );
        assert_eq!(parse_command("/stat@other_bot", "mybot"), None);
        assert_eq!(
            parse_command("/qpack rename #2 Лучшие перлы", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::QuotePack,
                args: "rename #2 Лучшие перлы".into()
            })
        );
        assert_eq!(
            parse_command("/qpos 1", "mybot"),
            Some(ParsedCommand {
                kind: BotCommand::QuotePosition,
                args: "1".into()
            })
        );
    }

    #[test]
    fn parses_quote_flags_and_combos() {
        let defaults = QuoteSettings::default_for(1, 2.0);
        let f = parse_quote_flags("-3 rmc p", &defaults, 10);
        assert_eq!(f.count, -3);
        assert!(f.include_reply);
        assert!(f.include_media);
        assert!(f.smart_crop);
        assert_eq!(f.output_mode, QuoteFlagOutput::PngDocument);

        let text_story = parse_quote_flags("t s mesh", &defaults, 10);
        assert!(text_story.text_only);
        assert!(!text_story.include_media);
        assert_eq!(text_story.output_mode, QuoteFlagOutput::StoryPhoto);
        assert_eq!(text_story.backdrop, QuoteBackdrop::Mesh);

        let img_classic = parse_quote_flags("i classic", &defaults, 10);
        assert_eq!(img_classic.output_mode, QuoteFlagOutput::BackdropPhoto);
        assert_eq!(img_classic.style, QuoteBubbleStyle::Classic);

        let clamped = parse_quote_flags("99 s2.5", &defaults, 10);
        assert_eq!(clamped.count, 10);
        assert_eq!(clamped.output_mode, QuoteFlagOutput::Sticker);
        assert!(clamped.include_reply);
        assert!(clamped.include_media);

        for arg in ["nr", "noreply", "no_reply"] {
            assert!(!parse_quote_flags(arg, &defaults, 10).include_reply);
        }
        let no_reply_text = parse_quote_flags("nrt", &defaults, 10);
        assert!(!no_reply_text.include_reply);
        assert!(no_reply_text.text_only);
        for (arg, output) in [
            ("nrp", QuoteFlagOutput::PngDocument),
            ("nri", QuoteFlagOutput::BackdropPhoto),
            ("nrs", QuoteFlagOutput::StoryPhoto),
        ] {
            let flags = parse_quote_flags(arg, &defaults, 10);
            assert!(!flags.include_reply);
            assert_eq!(flags.output_mode, output);
        }
    }
}
