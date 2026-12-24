use std::fmt::Write as _;
use std::time::{Duration, Instant};

use moka::ops::compute::Op;
use serde::Serialize;
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters};
use teloxide::prelude::*;
use teloxide::types::{
    BotCommand as TgBotCommand, BotCommandScope, InlineKeyboardButton, InlineKeyboardButtonKind,
    InlineKeyboardMarkup, LinkPreviewOptions, MessageId, ParseMode, ThreadId,
};
use tg_raw::payloads::SetMyCommandsExtSetters as _;
use tg_raw::{BotApi10Ext, BotCommandExt};

use crate::bot::commands::BotCommand;
use crate::bot::telegram::{
    delete_bot_message_group_with_trigger, fallback_reply_trigger_id, is_chat_admin,
    refresh_notice_cleanup, replace_event_notice, schedule_interactive_panel_cleanup,
    spawn_message_cleanup,
};
use crate::bot::{AppBot, AppState};
use crate::error::AppResult;

const PROJECT_SITE: &str = "https://websanya.github.io/slovobot-pro/ru/";
const HELP_DEBOUNCE: Duration = Duration::from_millis(600);
const HELP_NOTICE_KIND: &str = "help_hub";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureModule {
    Stats,
    Reputation,
    Quotes,
    Daily,
    Challenges,
    Fun,
    MiniApp,
    Core,
}

impl FeatureModule {
    pub const fn is_compiled(self) -> bool {
        match self {
            Self::Core => true,
            Self::Stats => cfg!(feature = "stats"),
            Self::Reputation => cfg!(feature = "reputation"),
            Self::Quotes => cfg!(feature = "quotes"),
            Self::Daily => cfg!(feature = "daily"),
            Self::Challenges => cfg!(feature = "challenges"),
            Self::Fun => cfg!(feature = "fun"),
            Self::MiniApp => cfg!(feature = "miniapp"),
        }
    }

    pub fn title(self) -> &'static str {
        MODULES
            .iter()
            .find(|module| module.feature == self)
            .expect("registered feature module")
            .title_ru
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct ChatModules {
    #[sqlx(rename = "module_stats")]
    pub stats: bool,
    #[sqlx(rename = "module_reputation")]
    pub reputation: bool,
    #[sqlx(rename = "module_quotes")]
    pub quotes: bool,
    #[sqlx(rename = "module_daily")]
    pub daily: bool,
    #[sqlx(rename = "module_challenges")]
    pub challenges: bool,
    #[sqlx(rename = "module_fun")]
    pub fun: bool,
    #[sqlx(rename = "module_miniapp")]
    pub miniapp: bool,
}

impl ChatModules {
    pub const fn new_chat_defaults() -> Self {
        Self {
            daily: false,
            challenges: false,
            fun: false,
            miniapp: false,
            ..Self::all_compiled()
        }
    }

    pub const fn all_compiled() -> Self {
        Self {
            stats: FeatureModule::Stats.is_compiled(),
            reputation: FeatureModule::Reputation.is_compiled(),
            quotes: FeatureModule::Quotes.is_compiled(),
            daily: FeatureModule::Daily.is_compiled(),
            challenges: FeatureModule::Challenges.is_compiled(),
            fun: FeatureModule::Fun.is_compiled(),
            miniapp: FeatureModule::MiniApp.is_compiled(),
        }
    }

    pub const fn is_enabled(&self, module: FeatureModule) -> bool {
        module.is_compiled()
            && match module {
                FeatureModule::Core => true,
                FeatureModule::Stats => self.stats,
                FeatureModule::Reputation => self.reputation,
                FeatureModule::Quotes => self.quotes,
                FeatureModule::Daily => self.daily,
                FeatureModule::Challenges => self.challenges,
                FeatureModule::Fun => self.fun,
                FeatureModule::MiniApp => self.miniapp,
            }
    }

    pub fn set(&mut self, module: FeatureModule, enabled: bool) {
        match module {
            FeatureModule::Core => {}
            FeatureModule::Stats => self.stats = enabled,
            FeatureModule::Reputation => self.reputation = enabled,
            FeatureModule::Quotes => self.quotes = enabled,
            FeatureModule::Daily => self.daily = enabled,
            FeatureModule::Challenges => self.challenges = enabled,
            FeatureModule::Fun => self.fun = enabled,
            FeatureModule::MiniApp => self.miniapp = enabled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpPage {
    Hub,
    Stats,
    Reputation,
    Quotes,
    Daily,
    Challenges,
    Fun,
    MiniApp,
    Privacy,
    AdminHub,
    AdminPriv,
    AdminGames,
    AdminPacks,
    All,
}

impl HelpPage {
    pub fn from_arg(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "stats" => Some(Self::Stats),
            "reputation" | "rep" => Some(Self::Reputation),
            "quotes" | "q" => Some(Self::Quotes),
            "daily" | "pidor" => Some(Self::Daily),
            "challenges" | "toxic" => Some(Self::Challenges),
            "fun" | "anek" => Some(Self::Fun),
            "miniapp" | "app" | "quiz" => Some(Self::MiniApp),
            "privacy" => Some(Self::Privacy),
            "admin" | "service" => Some(Self::AdminHub),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    const fn view(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Stats => "stats",
            Self::Reputation => "reputation",
            Self::Quotes => "quotes",
            Self::Daily => "daily",
            Self::Challenges => "challenges",
            Self::Fun => "fun",
            Self::MiniApp => "miniapp",
            Self::Privacy => "privacy",
            Self::AdminHub => "adm",
            Self::AdminPriv => "adm_priv",
            Self::AdminGames => "adm_gam",
            Self::AdminPacks => "adm_pck",
            Self::All => "all",
        }
    }

    pub const fn requires_admin(self) -> bool {
        matches!(
            self,
            Self::AdminHub | Self::AdminPriv | Self::AdminGames | Self::AdminPacks
        )
    }
}

struct Module {
    feature: FeatureModule,
    page: HelpPage,
    id: &'static str,
    icon: &'static str,
    title_ru: &'static str,
    title_en: &'static str,
    short_ru: &'static str,
    short_en: &'static str,
    help: &'static str,
}

impl Module {
    fn toggleable(&self) -> bool {
        self.feature != FeatureModule::Core
    }

    fn commands(&self) -> impl Iterator<Item = BotCommand> + '_ {
        BotCommand::ALL
            .into_iter()
            .filter(|cmd| cmd.feature_module() == self.feature)
    }
}

const MODULES: &[Module] = &[
    Module {
        feature: FeatureModule::Stats,
        page: HelpPage::Stats,
        id: "stats",
        icon: "📊",
        title_ru: "Статистика",
        title_en: "Stats",
        short_ru: "/stat, /me, /top и /mat показывают активность, частые слова и рейтинг мата.",
        short_en: "Chat activity, personal stats, frequent words and profanity leaderboard.",
        help: "/stat покажет активность чата.\n/me покажет вашу активность и мат-профиль.\n/top выведет частые слова чата.\n/mat покажет рейтинг матершинников (по %, по штукам и «Святые»), /mat me: ваш личный профиль, /mat quiz: квиз недели (для админов).\n\nВ личке попробуйте /me для сводки по общим чатам.",
    },
    Module {
        feature: FeatureModule::Reputation,
        page: HelpPage::Reputation,
        id: "reputation",
        icon: "👍",
        title_ru: "Репутация",
        title_en: "Reputation",
        short_ru: "Оценки сообщений, реакции и рейтинг участников.",
        short_en: "Message votes, reactions and member rankings.",
        help: "/rating покажет рейтинг.\n/rating_commands покажет слова и реакции для оценок.\n/rating_switch переключает уведомления (для админов).\n/tag &lt;тег&gt; в ответ на сообщение запустит голосование за тег участника, /untag снимет тег.\n\nОтветьте на сообщение «+», «-», «+3» или реакцией 👍 / 👎.",
    },
    Module {
        feature: FeatureModule::Quotes,
        page: HelpPage::Quotes,
        id: "quotes",
        icon: "🖼",
        title_ru: "Цитаты и стикеры",
        title_en: "Quotes & Stickers",
        short_ru: "Цитаты из сообщений, стикеры и паки чата.",
        short_en: "Quote cards, stickers and chat sticker packs.",
        help: "/q сделает цитату из сообщения.\n/qtop покажет частые стикеры.\n/qsettings и /qpack откроют настройки (для админов).\n\nОтветьте /q на сообщение. Попробуйте /q 3 для трех сообщений или /q i для фото на фоне.",
    },
    Module {
        feature: FeatureModule::Daily,
        page: HelpPage::Daily,
        id: "daily",
        icon: "🌈",
        title_ru: "Игры дня",
        title_en: "Daily Games",
        short_ru: "Ежедневные розыгрыши и рекорды участников.",
        short_en: "Daily draws and player records.",
        help: "/reg добавит вас в список участников, /unreg уберет.\n/pidor и /human запустят розыгрыш.\n/day_stats покажет результаты и рекорды.\n\nНапример, /day_stats month покажет итоги месяца.",
    },
    Module {
        feature: FeatureModule::Challenges,
        page: HelpPage::Challenges,
        id: "challenges",
        icon: "🔥",
        title_ru: "Челленджи",
        title_en: "Challenges",
        short_ru: "Корона токсика и серии «Без мата».",
        short_en: "The toxic crown and swear-free streaks.",
        help: "/toxic покажет корону и Зал славы.\n/nomat запустит серию «Без мата» или покажет таблицу.\n/words_top покажет рейтинги по категориям слов (мат, сленг, токсик, топ), /words_dict редактирует словари (для админов).\n/taboo запустит игру на время «продержись без слов».\n/nofuck_hardcore и /pardon доступны админам.\n\nОтветьте «Токсик» на сообщение, чтобы передать корону.",
    },
    Module {
        feature: FeatureModule::Fun,
        page: HelpPage::Fun,
        id: "fun",
        icon: "😂",
        title_ru: "Анекдоты и мемы",
        title_en: "Jokes & Memes",
        short_ru: "Анекдоты, гифки и стикеры для голосования.",
        short_en: "Jokes, GIFs and stickers to vote on.",
        help: "/anek пришлет анекдот, /ia сочинит его с нейросетью, если она подключена.\n/gif пришлет одобренную гифку, /gif new предложит гифку на оценку.\n/sticker и /sticker top покажут стикеры чата.\n\nПопробуйте /anek fresh или /gif new 3.",
    },
    Module {
        feature: FeatureModule::MiniApp,
        page: HelpPage::MiniApp,
        id: "miniapp",
        icon: "🎮",
        title_ru: "Mini App и викторина",
        title_en: "Mini App & Quiz",
        short_ru: "Игра «Угадай цитату» и интерактивная статистика чата.",
        short_en: "Guess the Quote game and interactive chat Wrapped.",
        help: "/app открывает Mini App чата с игрой «Угадай цитату» (Daily и Пати) и вкладкой «Статистика / Wrapped».\n/quiz_off включает или снимает ваш личный отказ от участия цитат в игре.",
    },
    Module {
        feature: FeatureModule::Core,
        page: HelpPage::Privacy,
        id: "core",
        icon: "⚙️",
        title_ru: "Бот и приватность",
        title_en: "Bot & Privacy",
        short_ru: "Справка, настройки данных, автоочистка и релизы.",
        short_en: "Help, data settings, auto-cleanup and releases.",
        help: "/del удалит ответ бота (ответьте на сообщение бота или вызовите без ответа для последнего).\n/privacy покажет, хранит ли чат тексты.\n/forget_me удалит ваши сохраненные тексты в этом чате.\n/start снова покажет приветствие, /settings откроет настройки для админов.\n\nНапример, админ может отключить архив текстов через /privacy archive off.",
    },
];

pub fn render_group_welcome(
    chat_id: i64,
    bot_is_admin: bool,
    archive_texts: bool,
    bot_username: &str,
    modules: ChatModules,
) -> (String, InlineKeyboardMarkup) {
    let summary = MODULES
        .iter()
        .filter(|module| module.toggleable() && modules.is_enabled(module.feature))
        .map(|module| format!("{} {}", module.icon, module.title_ru))
        .collect::<Vec<_>>()
        .join(" · ");
    let mut text = String::from("👋 <b>Я Словобот!</b>");
    if modules.is_enabled(FeatureModule::Quotes) {
        text.push_str("\n\nОтветьте /q на любое смешное сообщение, и я превращу его в стикер.");
    } else if modules.is_enabled(FeatureModule::Reputation) {
        text.push_str(
            "\n\nОтветьте «+» или реакцией 👍 на полезное сообщение, чтобы оценить участника.",
        );
    } else if modules.is_enabled(FeatureModule::Stats) {
        text.push_str("\n\nЯ уже считаю статистику общения в этом чате: проверьте /stat и /top.");
    }
    if !summary.is_empty() {
        write!(text, "\n\nВключены модули: {summary}").expect("writing to a string");
    }
    let archive_state = if archive_texts {
        "включен"
    } else {
        "выключен"
    };
    write!(
        text,
        "\n🔒 Архив текстов: {archive_state} (/privacy, удалить свои: /forget_me)"
    )
    .expect("writing to a string");
    if !bot_is_admin {
        text.push_str(
            "\n\n⚠️ Выдайте право «Удалять сообщения» (администратор), чтобы я видел сообщения, реакции и убирал шум.",
        );
    }
    let bot_name = effective_bot_username(bot_username);
    let markup = InlineKeyboardMarkup::new([[
        InlineKeyboardButton::callback("📚 Возможности", callback_data(chat_id, "open", 0)),
        InlineKeyboardButton::url(
            "⚙️ Настроить чат",
            format!("https://t.me/{bot_name}?start=cfg_{chat_id}")
                .parse()
                .expect("valid Telegram deep link"),
        ),
    ]]);
    (text, markup)
}

fn effective_bot_username(bot_username: &str) -> &str {
    if bot_username.is_empty() {
        "slovobot_pro_bot"
    } else {
        bot_username
    }
}

pub fn private_help_keyboard(bot_username: &str) -> InlineKeyboardMarkup {
    let bot_name = effective_bot_username(bot_username);
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::url(
            "➕ Добавить в группу",
            format!("https://t.me/{bot_name}?startgroup=landing&admin=delete_messages")
                .parse()
                .expect("valid Telegram deep link"),
        )],
        vec![
            InlineKeyboardButton::callback("⚙️ Настроить группы", "cfg:0:list:0"),
            site_button("🌐 Сайт проекта", ""),
        ],
    ])
}

fn callback_data(chat_id: i64, view: &str, owner_uid: u64) -> String {
    format!("h1:{chat_id}:{view}:{owner_uid}")
}

fn site_button(label: &str, fragment: &str) -> InlineKeyboardButton {
    InlineKeyboardButton::url(
        label,
        format!("{PROJECT_SITE}{fragment}")
            .parse()
            .expect("valid project URL"),
    )
}

pub fn render_help_page(
    chat_id: i64,
    owner_uid: u64,
    page: HelpPage,
    modules: ChatModules,
) -> (String, InlineKeyboardMarkup) {
    let button = |label, target: HelpPage| {
        InlineKeyboardButton::callback(label, callback_data(chat_id, target.view(), owner_uid))
    };
    let back = || vec![button("← Все модули", HelpPage::Hub)];
    let close_button =
        InlineKeyboardButton::callback("❌ Закрыть", callback_data(chat_id, "close", 0));
    let (text, rows) = match page {
        HelpPage::Hub => {
            let active: Vec<_> = MODULES
                .iter()
                .filter(|module| module.toggleable() && modules.is_enabled(module.feature))
                .collect();
            let mut text = String::from("<b>Возможности чата</b>\n\n");
            for module in &active {
                writeln!(
                    text,
                    "{} <b>{}</b> · {}",
                    module.icon, module.title_ru, module.short_ru
                )
                .expect("writing to a string");
            }
            if active.is_empty() {
                text.push_str("Сейчас все дополнительные модули выключены. Администратор может включить их в /settings.\n");
            }
            let mut rows = active
                .chunks(2)
                .map(|pair| {
                    pair.iter()
                        .map(|module| {
                            InlineKeyboardButton::callback(
                                format!("{} {}", module.icon, module.title_ru),
                                callback_data(chat_id, module.page.view(), 0),
                            )
                        })
                        .collect()
                })
                .collect::<Vec<Vec<_>>>();
            rows.push(vec![
                InlineKeyboardButton::callback("🚀 Открыть App", "hrun:app"),
                button("🛠 Админам", HelpPage::AdminHub),
            ]);
            rows.push(vec![
                button("📋 Все команды", HelpPage::All),
                button("🔒 Приватность", HelpPage::Privacy),
                close_button,
            ]);
            rows.push(vec![site_button("🌐 Подробно на сайте", "#modules")]);
            (text, rows)
        }
        HelpPage::AdminHub => (
            "<b>Служебные команды</b>\n\nНастройки архива, релизов, игр и стикерпаков.\n/privacy покажет состояние архива, /cleanup время показа служебных сообщений.".to_owned(),
            vec![
                vec![button("🔒 Приватность и релизы", HelpPage::AdminPriv)],
                vec![button("🎛 Игры, карма и медиа", HelpPage::AdminGames)],
                vec![button("📦 Стикерпаки и цитаты", HelpPage::AdminPacks)],
                back(),
            ],
        ),
        HelpPage::AdminPriv | HelpPage::AdminGames | HelpPage::AdminPacks => {
            let text = match page {
                HelpPage::AdminPriv => "<b>🔒 Приватность и релизы</b>\n\n/privacy управляет архивом.\n/cooldown настраивает частоту команд.\n/cleanup 60 удаляет служебные ответы через минуту.\n/changelog показывает релизы, /changelog_status состояние рассылки, /changelog_post переключает ее.",
                HelpPage::AdminGames => "<b>🎛 Игры, карма и медиа</b>\n\n/day_settings настраивает игры дня.\n/rating_commands меняет слова и реакции для оценок, /rating_switch переключает уведомления.\n/gif_off переключает гифки.\n/nofuck_hardcore переключает хардкор-режим, /pardon отменяет ложный сброс.",
                HelpPage::AdminPacks => "<b>📦 Стикерпаки и цитаты</b>\n\n/qsettings настраивает цитаты, /qpack открывает управление паками.\nОтветьте /qs на стикер или фото, чтобы сохранить, /qd чтобы удалить, или /qpos 3 чтобы переместить на третье место.",
                _ => unreachable!(),
            };
            (text.to_owned(), vec![vec![button("← Админам", HelpPage::AdminHub)], back()])
        }
        HelpPage::All => {
            let mut text = String::from("<b>Все команды группы</b>");
            for module in MODULES.iter().filter(|module| modules.is_enabled(module.feature)) {
                let commands = module.commands().map(|cmd| format!("/{}", cmd.metric_name()))
                    .collect::<Vec<_>>().join(" · ");
                write!(text, "\n\n{} <b>{}</b>\n{commands}", module.icon, module.title_ru)
                    .expect("writing to a string");
            }
            (text, vec![back()])
        }
        HelpPage::Stats | HelpPage::Reputation | HelpPage::Quotes | HelpPage::Daily
        | HelpPage::Challenges | HelpPage::Fun | HelpPage::MiniApp | HelpPage::Privacy => {
            let module = MODULES.iter().find(|module| module.page == page).expect("registered help page");
            let enabled = modules.is_enabled(module.feature);
            let text = if enabled {
                format!("{} <b>{}</b>\n\n{}", module.icon, module.title_ru, module.help)
            } else {
                disabled_module_message(module.feature)
            };
            let mut rows = Vec::new();
            if enabled {
                let launchers: Vec<Vec<InlineKeyboardButton>> = match page {
                    HelpPage::Stats => vec![vec![
                        InlineKeyboardButton::callback("📊 Чат", "hrun:stat"),
                        InlineKeyboardButton::callback("👤 Я", "hrun:me"),
                        InlineKeyboardButton::callback("🔤 Топ слов", "hrun:top"),
                    ]],
                    HelpPage::Reputation => vec![vec![InlineKeyboardButton::callback(
                        "🏆 Рейтинг",
                        "hrun:rating",
                    )]],
                    HelpPage::Quotes => vec![vec![
                        InlineKeyboardButton::callback("🏆 Топ стикеров", "hrun:qtop"),
                        InlineKeyboardButton::callback("📦 Паки", "hrun:qpack"),
                    ]],
                    HelpPage::Daily => vec![
                        vec![
                            InlineKeyboardButton::callback("🙋 Участвовать", "hrun:reg"),
                            InlineKeyboardButton::callback("🎲 Пидор дня", "hrun:pidor"),
                        ],
                        vec![
                            InlineKeyboardButton::callback("👑 Человек дня", "hrun:human"),
                            InlineKeyboardButton::callback("🏆 Статистика", "hrun:day_stats"),
                        ],
                    ],
                    HelpPage::Challenges => vec![
                        vec![
                            InlineKeyboardButton::callback("🙊 Токсик", "hrun:toxic"),
                            InlineKeyboardButton::callback("👮‍♂️ Без мата", "hrun:nomat"),
                        ],
                        vec![
                            InlineKeyboardButton::callback("🔤 Топ слов", "hrun:words_top"),
                            InlineKeyboardButton::callback("🚫 Табу", "hrun:taboo"),
                        ],
                    ],
                    HelpPage::Fun => vec![vec![
                        InlineKeyboardButton::callback("😂 Анекдот", "hrun:anek"),
                        InlineKeyboardButton::callback("🎬 Гифка", "hrun:gif"),
                        InlineKeyboardButton::callback("🎭 Стикер", "hrun:sticker"),
                    ]],
                    HelpPage::MiniApp => vec![vec![
                        InlineKeyboardButton::callback("🚀 Открыть App", "hrun:app"),
                        InlineKeyboardButton::callback("🔕 Откл. цитаты в квизе", "hrun:quiz_off"),
                    ]],
                    HelpPage::Privacy => vec![vec![
                        InlineKeyboardButton::callback("🔒 Статус архива", "hrun:privacy"),
                        InlineKeyboardButton::callback("📜 Что нового", "hrun:changelog"),
                    ]],
                    _ => Vec::new(),
                };
                rows.extend(launchers);
            }
            rows.push(vec![
                button("← Все модули", HelpPage::Hub),
                close_button,
            ]);
            rows.push(vec![site_button("🌐 На сайте", &format!("#{}", module.id))]);
            (text, rows)
        }
    };
    (text, InlineKeyboardMarkup::new(rows))
}

#[allow(clippy::too_many_arguments)]
pub fn enqueue_help_page(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    owner_uid: u64,
    page: HelpPage,
    modules: ChatModules,
) {
    let (text, markup) = render_help_page(chat_id.0, owner_uid, page, modules);
    state
        .outbound
        .enqueue_help_hub(bot, state, chat_id, thread_id, reply_to, text, markup);
}

pub(super) async fn track_help_hub(
    bot: &AppBot,
    state: &AppState,
    sent: &Message,
) -> AppResult<()> {
    if !(sent.chat.is_group() || sent.chat.is_supergroup()) || sent.id.0 <= 0 {
        return Ok(());
    }
    let actual_thread = sent.thread_id.map_or(1, |id| id.0.0).max(1);
    if let Some((previous, _)) = replace_event_notice(
        state.db.pool(),
        sent.chat.id,
        actual_thread,
        HELP_NOTICE_KIND,
        sent.id,
        0,
    )
    .await?
    {
        spawn_message_cleanup(bot, state, sent.chat.id, previous, Duration::ZERO);
        if previous == sent.id {
            return Ok(());
        }
    }
    state
        .active_help_hubs
        .insert((sent.chat.id.0, actual_thread), sent.id.0);
    schedule_interactive_panel_cleanup(bot, state, sent).await
}

fn is_help_panel_message(msg: &Message, data: &str) -> bool {
    msg.reply_markup().is_some_and(|markup| {
        markup.inline_keyboard.iter().flatten().any(|button| {
            matches!(&button.kind, InlineKeyboardButtonKind::CallbackData(value) if value == data)
        })
    })
}

pub async fn handle_help_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let mut parts = data.split(':');
    let (Some("h1"), Some(chat), Some(view), Some(owner), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    let (Ok(chat_id), Ok(owner_uid), Some(msg)) = (
        chat.parse::<i64>(),
        owner.parse::<u64>(),
        q.regular_message(),
    ) else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    let is_group = msg.chat.is_group() || msg.chat.is_supergroup();
    if msg.chat.id.0 != chat_id
        || (!is_group && !msg.chat.is_private())
        || !msg
            .from
            .as_ref()
            .is_some_and(|user| user.is_bot && user.id.0 as i64 == state.bot_user_id)
        || !is_help_panel_message(msg, data)
    {
        bot.answer_callback_query(q.id.clone())
            .text("Эта кнопка не относится к этому меню.")
            .show_alert(true)
            .await?;
        return Ok(());
    }

    let actual_thread = msg.thread_id.map_or(1, |id| id.0.0).max(1);
    if view == "close" {
        let clicker_id = i64::try_from(q.from.id.0).unwrap_or(0);
        let known_owner = state
            .bot_message_owners
            .get(&(chat_id, msg.id.0))
            .or_else(|| {
                msg.reply_to_message().and_then(|parent| {
                    let from = parent.from.as_ref()?;
                    let uid = i64::try_from(from.id.0).unwrap_or(0);
                    if from.is_bot || uid <= 0 || uid == 777_000 {
                        return None;
                    }
                    Some(uid)
                })
            });
        if is_group {
            let is_owner = known_owner.is_some_and(|uid| uid > 0 && clicker_id == uid);
            let allowed =
                is_owner || is_chat_admin(bot, &state.metrics, msg.chat.id, q.from.id).await;
            if !allowed {
                bot.answer_callback_query(q.id.clone())
                    .text("Закрыть панель может автор команды или администратор чата.")
                    .show_alert(true)
                    .await?;
                return Ok(());
            }
            match delete_bot_message_group_with_trigger(
                bot,
                state,
                msg.chat.id,
                msg.id,
                None,
                fallback_reply_trigger_id(msg),
            )
            .await
            {
                Ok(crate::bot::telegram::DeleteBotMessageOutcome::CantBeDeleted) => {
                    let _ = bot
                        .answer_callback_query(q.id.clone())
                        .text("Telegram не позволяет удалить сообщения старше 48 часов или без прав администратора.")
                        .show_alert(true)
                        .await;
                }
                Ok(_) => {
                    state
                        .active_help_hubs
                        .remove_if(&(chat_id, actual_thread), |_, id| *id == msg.id.0);
                    let _ = bot.answer_callback_query(q.id.clone()).await;
                }
                Err(err) => {
                    tracing::warn!(
                        chat_id = msg.chat.id.0,
                        message_id = msg.id.0,
                        error_kind = err.kind_str(),
                        "failed closing help hub panel"
                    );
                    let _ = bot
                        .answer_callback_query(q.id.clone())
                        .text("Не удалось закрыть панель.")
                        .show_alert(true)
                        .await;
                }
            }
        } else {
            let _ = bot.delete_message(msg.chat.id, msg.id).await;
            let _ = bot.answer_callback_query(q.id.clone()).await;
        }
        return Ok(());
    }

    if view == "open" && owner_uid == 0 {
        if allow_help_interaction(state, msg) {
            let chat_modules = if is_group {
                state.chat_settings().chat_modules(chat_id).await?
            } else {
                ChatModules::all_compiled()
            };
            enqueue_help_page(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                None,
                0,
                HelpPage::Hub,
                chat_modules,
            );
        }
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    }

    let page = match view {
        "hub" => HelpPage::Hub,
        "adm" => HelpPage::AdminHub,
        "adm_priv" => HelpPage::AdminPriv,
        "adm_gam" => HelpPage::AdminGames,
        "adm_pck" => HelpPage::AdminPacks,
        view => match HelpPage::from_arg(view).filter(|page| page.view() == view) {
            Some(page) => page,
            None => {
                bot.answer_callback_query(q.id.clone()).await?;
                return Ok(());
            }
        },
    };
    let needs_admin = page.requires_admin();
    if is_group && needs_admin && !is_chat_admin(bot, &state.metrics, msg.chat.id, q.from.id).await
    {
        bot.answer_callback_query(q.id.clone())
            .text("Только для администраторов чата")
            .show_alert(true)
            .await?;
        return Ok(());
    }

    let ready = if is_group {
        let replaced = state
            .active_help_hubs
            .get(&(chat_id, actual_thread))
            .is_some_and(|active| *active != msg.id.0);
        if replaced || !allow_help_interaction(state, msg) {
            Ok(false)
        } else {
            refresh_notice_cleanup(
                bot,
                state,
                msg.chat.id,
                actual_thread,
                msg.id,
                HELP_NOTICE_KIND,
            )
            .await
        }
    } else {
        Ok(allow_help_interaction(state, msg))
    };
    bot.answer_callback_query(q.id.clone()).await?;
    if !ready? {
        return Ok(());
    }
    let modules = if is_group {
        state.chat_settings().chat_modules(chat_id).await?
    } else {
        ChatModules::all_compiled()
    };
    let (text, markup) = render_help_page(chat_id, 0, page, modules);
    let result = bot
        .edit_message_text(msg.chat.id, msg.id, text)
        .parse_mode(ParseMode::Html)
        .link_preview_options(LinkPreviewOptions {
            is_disabled: true,
            url: None,
            prefer_small_media: false,
            prefer_large_media: false,
            show_above_text: false,
        })
        .reply_markup(markup)
        .await;
    match result {
        Ok(_) | Err(teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn allow_help_interaction(state: &AppState, msg: &Message) -> bool {
    let now = Instant::now();
    let mut allowed = false;
    state
        .help_debounce
        .entry((msg.chat.id.0, msg.id.0))
        .and_compute_with(|entry| {
            if entry
                .is_some_and(|entry| now.saturating_duration_since(*entry.value()) < HELP_DEBOUNCE)
            {
                return Op::Nop;
            }
            allowed = true;
            Op::Put(now)
        });
    allowed
}

pub fn disabled_module_message(module: FeatureModule) -> String {
    format!(
        "Модуль «{}» отключен в этом чате. Администратор может включить его в настройках.",
        module.title()
    )
}

pub fn llm_configured(cfg: &crate::config::LlmConfig) -> bool {
    #[cfg(feature = "fun")]
    return crate::features::jokes::is_llm_configured(cfg);
    #[cfg(not(feature = "fun"))]
    {
        let _ = cfg;
        false
    }
}

const GROUP_COMMANDS: &[(BotCommand, &str)] = {
    use BotCommand::*;
    &[
        (Quote, "Сделать стикер-цитату (ответ на пост)"),
        (Stat, "Статистика чата по периодам"),
        (Me, "Моя статистика и PNG-карточка"),
        (Pidor, "Ежедневная игра «Пидор дня»"),
        (Human, "Ежедневная игра «Человек дня»"),
        (Rating, "Рейтинг репутации участников"),
        (Top, "Топ 20 частых слов чата"),
        (Anek, "Случайный анекдот или поиск по теме"),
        (Gif, "Гифка из общего пула с оценкой"),
        (Sticker, "Стикер из пула чата с оценкой"),
        (Delete, "Удалить сообщение бота (ответ или последнее)"),
        (QuoteTop, "Топ стикеров и паков чата"),
        (Mat, "Рейтинг матершинников (% и количество)"),
        (Nomat, "Серия «Без мата» и рекорды"),
        (Toxic, "Текущий токсик чата и Зал славы"),
        (WordsTop, "Топ слов по категориям"),
        (DayStats, "Статистика и рекорды игр дня"),
        (Taboo, "Игра на время без запрещенных слов"),
        (Tag, "Голосование за тег участника"),
        (Untag, "Снять тег с участника"),
        (Reg, "Записаться в ежедневные игры"),
        (Unreg, "Выйти из ежедневных игр"),
        (Summary, "Последнее вечернее саммари дня"),
        (App, "Mini App: стата, игры и настройки"),
        (Help, "Каталог команд и быстрый запуск"),
        (QuizOff, "Отключить мои цитаты в викторине"),
        (ForgetMe, "Стереть мои сохраненные тексты"),
        (Changelog, "История версий и обновлений бота"),
        (Start, "О боте и стартовая справка"),
    ]
};

const ADMIN_COMMANDS: &[(BotCommand, &str)] = {
    use BotCommand::*;
    &[
        (QuoteSave, "Сохранить стикер или фото в пак"),
        (QuoteDelete, "Удалить стикер из пака цитат"),
        (QuotePosition, "Переместить стикер в паке цитат"),
        (QuotePack, "Стикерпаки цитат: создать, импорт"),
        (QuoteSettings, "Стиль, фон и формат цитат /q"),
        (Settings, "Настройки чата (панель админа)"),
        (Cleanup, "Автоудаление ответов и команд"),
        (Cooldown, "Кулдауны команд в чате"),
        (Privacy, "Архив текстов и приватность чата"),
        (DaySettings, "Настройки и авторозыгрыш игр дня"),
        (RatingCommands, "Слова и реакции для репутации"),
        (RatingSwitch, "Вкл/выкл уведомления о репутации"),
        (WordsDict, "Словари категорий и табу"),
        (NofuckHardcore, "Хардкор-режим «Без мата»"),
        (Pardon, "Отменить ложный сброс «Без мата»"),
        (GifOff, "Вкл/выкл гифки в чате"),
        (ChangelogPost, "Опубликовать анонс новой версии"),
        (ChangelogStatus, "Статус рассылки обновлений"),
    ]
};

const PRIVATE_COMMANDS: &[(BotCommand, &str)] = {
    use BotCommand::*;
    &[
        (App, "Открыть Mini App для моих чатов"),
        (Settings, "Настройки моих групп"),
        (Me, "Моя статистика по всем чатам"),
        (Top, "Мои частые слова"),
        (Anek, "Случайный анекдот или поиск"),
        (Help, "Каталог команд и справка"),
        (Privacy, "Приватность и мои данные"),
        (ForgetMe, "Стереть мои тексты в выбранном чате"),
        (Changelog, "История версий и обновлений бота"),
        (Start, "Приветствие и список возможностей"),
    ]
};

fn insert_admin_commands(group: &[TgBotCommand], admin: Vec<TgBotCommand>) -> Vec<TgBotCommand> {
    let mut out = Vec::with_capacity(group.len() + admin.len());
    out.extend_from_slice(group);
    out.extend(admin);
    out
}

fn private_command_entries(llm_configured: bool) -> Vec<(BotCommand, &'static str)> {
    use BotCommand::*;
    let mut entries = Vec::with_capacity(PRIVATE_COMMANDS.len() + usize::from(llm_configured));
    for &(cmd, description) in PRIVATE_COMMANDS {
        entries.push((cmd, description));
        if cmd == Anek && llm_configured {
            entries.push((AiAnek, "Анекдот от нейросети"));
        }
    }
    entries
}

fn commands_for(
    modules: ChatModules,
    entries: impl IntoIterator<Item = (BotCommand, &'static str)>,
) -> Vec<TgBotCommand> {
    entries
        .into_iter()
        .filter(|(cmd, _)| modules.is_enabled(cmd.feature_module()))
        .map(|(cmd, description)| TgBotCommand::new(cmd.metric_name(), description))
        .collect()
}

pub fn scoped_commands(
    llm_configured: bool,
) -> (Vec<TgBotCommand>, Vec<TgBotCommand>, Vec<TgBotCommand>) {
    let modules = ChatModules::all_compiled();
    let group = commands_for(modules, GROUP_COMMANDS.iter().copied());
    let admin = insert_admin_commands(
        &group,
        commands_for(modules, ADMIN_COMMANDS.iter().copied()),
    );
    let private = commands_for(modules, private_command_entries(llm_configured));
    (group, admin, private)
}

fn group_command_entries(llm_configured: bool) -> Vec<(BotCommand, &'static str)> {
    use BotCommand::*;
    let mut entries = Vec::with_capacity(GROUP_COMMANDS.len() + usize::from(llm_configured));
    for &(cmd, description) in GROUP_COMMANDS {
        entries.push((cmd, description));
        if cmd == Anek && llm_configured {
            entries.push((AiAnek, "Анекдот от нейросети"));
        }
    }
    entries
}

pub fn scoped_chat_commands(modules: ChatModules, llm_configured: bool) -> Vec<TgBotCommand> {
    commands_for(modules, group_command_entries(llm_configured))
}

/// Group commands that should carry Bot API 10.2+ `BotCommand.is_ephemeral = true`
/// so invoking them in groups does not clutter public chat history.
pub fn is_ephemeral_group_command(command_name: &str) -> bool {
    matches!(
        command_name,
        "help"
            | "privacy"
            | "forget_me"
            | "quiz_off"
            | "changelog"
            | "app"
            | "summary"
            | "settings"
    )
}

pub fn to_bot_commands_ext(commands: Vec<TgBotCommand>, group_scope: bool) -> Vec<BotCommandExt> {
    commands
        .into_iter()
        .map(|cmd| {
            let eph = group_scope && is_ephemeral_group_command(&cmd.command);
            BotCommandExt::from(cmd).ephemeral(eph)
        })
        .collect()
}

pub async fn sync_chat_commands(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    modules: ChatModules,
) -> AppResult<()> {
    if state.synced_chat_commands.get(&chat_id.0) == Some(modules) {
        return Ok(());
    }

    let group = scoped_chat_commands(modules, llm_configured(&state.cfg.llm));
    let admin = insert_admin_commands(
        &group,
        commands_for(modules, ADMIN_COMMANDS.iter().copied()),
    );
    for (scope, commands) in [
        (
            BotCommandScope::Chat {
                chat_id: chat_id.into(),
            },
            group,
        ),
        (
            BotCommandScope::ChatAdministrators {
                chat_id: chat_id.into(),
            },
            admin,
        ),
    ] {
        bot.set_my_commands_ext(to_bot_commands_ext(commands, true))
            .scope(scope)
            .send_with_ephemeral_fallback()
            .await
            .map_err(|err| err.request_error)
            .inspect_err(|err| state.metrics.record_telegram_error(err))?;
    }
    state.synced_chat_commands.insert(chat_id.0, modules);
    Ok(())
}

pub fn export_modules_json() -> String {
    #[derive(Serialize)]
    struct Command {
        name: &'static str,
        admin_only: bool,
    }
    #[derive(Serialize)]
    struct ExportModule {
        id: &'static str,
        icon: &'static str,
        title_ru: &'static str,
        title_en: &'static str,
        short_ru: &'static str,
        short_en: &'static str,
        toggleable: bool,
        anchor: String,
        commands: Vec<Command>,
    }
    #[derive(Serialize)]
    struct Export {
        version: &'static str,
        modules: Vec<ExportModule>,
    }
    let export = Export {
        version: env!("CARGO_PKG_VERSION"),
        modules: MODULES
            .iter()
            .map(|module| ExportModule {
                id: module.id,
                icon: module.icon,
                title_ru: module.title_ru,
                title_en: module.title_en,
                short_ru: module.short_ru,
                short_en: module.short_en,
                toggleable: module.toggleable(),
                anchor: format!("#{}", module.id),
                commands: module
                    .commands()
                    .map(|cmd| Command {
                        name: cmd.metric_name(),
                        admin_only: cmd.is_admin_only(),
                    })
                    .collect(),
            })
            .collect(),
    };
    serde_json::to_string_pretty(&export).expect("module registry is serializable") + "\n"
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use super::*;

    fn assert_typography(text: &str) {
        assert!(!text.contains(['ё', 'Ё', '—', '\u{202f}']), "{text}");
        assert!(!text.contains("--"), "{text}");
    }

    fn assert_markup(markup: InlineKeyboardMarkup) {
        for button in markup.inline_keyboard.into_iter().flatten() {
            assert_typography(&button.text);
            if let InlineKeyboardButtonKind::CallbackData(data) = button.kind {
                assert!(data.len() <= 64, "{data}");
            }
        }
    }

    #[test]
    fn registry_covers_each_command_once_and_matches_site_export() {
        let expected = BotCommand::ALL.into_iter().collect::<HashSet<_>>();
        let mut commands = HashSet::new();
        let mut names = HashSet::new();
        let mut module_ids = HashSet::new();
        let mut pages = HashSet::new();
        assert_eq!(
            MODULES.iter().filter(|module| module.toggleable()).count(),
            7
        );
        for module in MODULES {
            assert!(module_ids.insert(module.id));
            assert!(pages.insert(module.page.view()));
            assert!(module.commands().next().is_some(), "{}", module.id);
            for command in module.commands() {
                assert!(commands.insert(command), "{command:?}");
                assert!(names.insert(command.metric_name()), "{command:?}");
                assert_eq!(BotCommand::parse_name(command.metric_name()), Some(command));
            }
        }
        assert_eq!(expected.len(), BotCommand::ALL.len());
        assert_eq!(commands, expected);

        let json = export_modules_json();
        assert_typography(&json);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("site/modules.json");
        assert_eq!(std::fs::read_to_string(path).unwrap(), json);
    }

    #[test]
    fn panels_use_valid_typography_and_fit_callback_data_limit() {
        for page in [
            HelpPage::Hub,
            HelpPage::AdminHub,
            HelpPage::AdminPriv,
            HelpPage::AdminGames,
            HelpPage::AdminPacks,
            HelpPage::All,
        ]
        .into_iter()
        .chain(MODULES.iter().map(|module| module.page))
        {
            let (text, markup) =
                render_help_page(i64::MIN, u64::MAX, page, ChatModules::all_compiled());
            assert_typography(&text);
            assert_markup(markup);
        }
        for is_admin in [false, true] {
            let (text, markup) = render_group_welcome(
                i64::MIN,
                is_admin,
                true,
                "slovobot_pro_bot",
                ChatModules::all_compiled(),
            );
            assert_typography(&text);
            assert_eq!(text.contains("⚠️ Выдайте право"), !is_admin);
            assert_markup(markup);
        }
        assert_markup(private_help_keyboard(""));
        for text in [
            include_str!("../message_defaults/group_help.html"),
            include_str!("../message_defaults/group_service.html"),
            include_str!("../message_defaults/group_welcome.html"),
            include_str!("../message_defaults/private_help.html"),
        ] {
            assert_typography(text);
        }
    }

    #[test]
    fn scoped_commands_have_the_expected_order_and_llm_gate() {
        let compiled = |names: &[&str]| {
            names
                .iter()
                .copied()
                .filter(|name| {
                    BotCommand::ALL
                        .into_iter()
                        .any(|cmd| cmd.metric_name() == *name && cmd.feature_module().is_compiled())
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let names = |commands: Vec<TgBotCommand>| {
            commands
                .into_iter()
                .map(|command| {
                    assert_typography(&command.description);
                    command.command
                })
                .collect::<Vec<_>>()
        };
        let (group, admin, private) = scoped_commands(false);
        let (group_llm, admin_llm, private_llm) = scoped_commands(true);
        assert_eq!(group, group_llm);
        assert_eq!(admin, admin_llm);
        let group_expected = [
            "q",
            "stat",
            "me",
            "pidor",
            "human",
            "rating",
            "top",
            "anek",
            "gif",
            "sticker",
            "del",
            "qtop",
            "mat",
            "nomat",
            "toxic",
            "words_top",
            "day_stats",
            "taboo",
            "tag",
            "untag",
            "reg",
            "unreg",
            "summary",
            "app",
            "help",
            "quiz_off",
            "forget_me",
            "changelog",
            "start",
        ];
        assert_eq!(names(group), compiled(&group_expected));
        assert_eq!(names(group_llm), compiled(&group_expected));

        let mut admin_expected = group_expected.to_vec();
        admin_expected.extend([
            "qs",
            "qd",
            "qpos",
            "qpack",
            "qsettings",
            "settings",
            "cleanup",
            "cooldown",
            "privacy",
            "day_settings",
            "rating_commands",
            "rating_switch",
            "words_dict",
            "nofuck_hardcore",
            "pardon",
            "gif_off",
            "changelog_post",
            "changelog_status",
        ]);
        assert_eq!(names(admin), compiled(&admin_expected));
        assert_eq!(names(admin_llm), compiled(&admin_expected));

        // Verify every single compiled command in BotCommand::ALL is covered in group/admin slash menu.
        let mut covered: std::collections::HashSet<String> =
            admin_expected.iter().map(|s| (*s).to_owned()).collect();
        covered.insert("ia".to_owned());
        for cmd in BotCommand::ALL {
            if cmd.feature_module().is_compiled() {
                assert!(
                    covered.contains(cmd.metric_name()),
                    "command /{} missing from Telegram slash autocomplete",
                    cmd.metric_name()
                );
            }
        }

        assert_eq!(
            names(private),
            compiled(&[
                "app",
                "settings",
                "me",
                "top",
                "anek",
                "help",
                "privacy",
                "forget_me",
                "changelog",
                "start",
            ])
        );
        assert_eq!(
            names(private_llm),
            compiled(&[
                "app",
                "settings",
                "me",
                "top",
                "anek",
                "ia",
                "help",
                "privacy",
                "forget_me",
                "changelog",
                "start",
            ])
        );
    }

    #[test]
    fn scoped_commands_prefix_collisions_are_ordered() {
        let names = |commands: Vec<TgBotCommand>| {
            commands
                .into_iter()
                .map(|command| command.command)
                .collect::<Vec<_>>()
        };
        let (group, admin, _) = scoped_commands(false);
        let (_, _, private_llm) = scoped_commands(true);
        let group = names(group);
        let admin = names(admin);
        let private_llm = names(private_llm);

        // a) a strict prefix must be listed before the command it extends
        for scope in [&group, &admin, &private_llm] {
            for (i, a) in scope.iter().enumerate() {
                for (j, b) in scope.iter().enumerate() {
                    if b.starts_with(a.as_str()) && b != a {
                        assert!(i < j, "/{a} is a prefix of /{b}, so /{a} must come first");
                    }
                }
            }
        }

        // b) admin scope: first prefix match per command
        let first_match = [
            ("q", "q"),
            ("s", "stat"),
            ("m", "me"),
            ("p", "pidor"),
            ("h", "human"),
            ("r", "rating"),
            ("t", "top"),
            ("a", "anek"),
            ("g", "gif"),
            ("d", "del"),
            ("n", "nomat"),
            ("w", "words_top"),
            ("c", "changelog"),
        ];
        for (prefix, expected) in first_match {
            if !BotCommand::ALL
                .into_iter()
                .any(|cmd| cmd.metric_name() == expected && cmd.feature_module().is_compiled())
            {
                continue;
            }
            let first = admin
                .iter()
                .find(|name| name.starts_with(prefix))
                .map(String::as_str)
                .unwrap_or_else(|| panic!("no admin command starts with /{prefix}"));
            assert_eq!(first, expected, "/{prefix} must resolve to /{expected}");
        }

        // c) scoped_chat_commands puts ia right after anek when llm is configured
        if cfg!(feature = "fun") {
            let chat = names(scoped_chat_commands(ChatModules::all_compiled(), true));
            let anek = chat
                .iter()
                .position(|name| name == "anek")
                .expect("anek must be present in the chat scope");
            assert_eq!(
                chat.get(anek + 1).map(String::as_str),
                Some("ia"),
                "ia must come right after anek"
            );
        }
    }
}
