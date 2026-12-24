//! Parameterized Bot API 10.5 button appearance policy for `slovobot-pro`.
//!
//! Maps every interactive button in the bot to a semantic [`tg_raw::ButtonRole`] +
//! optional icon key and resolves the final style/icon via [`tg_raw::ButtonTheme`]
//! configured in `[telegram.buttons]`.

use serde_json::Value;
use tg_raw::{ButtonAppearance, ButtonPolicy, ButtonRole, ButtonTheme};

/// Slovobot button policy driven by a user-configurable [`ButtonTheme`].
#[derive(Debug, Clone)]
pub struct SlovobotButtonPolicy {
    theme: ButtonTheme,
}

impl SlovobotButtonPolicy {
    pub fn new(theme: ButtonTheme) -> Self {
        Self { theme }
    }

    pub fn theme(&self) -> &ButtonTheme {
        &self.theme
    }

    /// Classifies a serialized button JSON object into `(ButtonRole, Option<icon_key>)`.
    fn classify(button: &Value, is_group: bool) -> (ButtonRole, Option<&'static str>) {
        let text = button.get("text").and_then(Value::as_str).unwrap_or("");

        if let Some(data) = button.get("callback_data").and_then(Value::as_str) {
            // Destructive / negative actions
            if data.starts_with("del:") {
                return (ButtonRole::Destructive, Some("delete"));
            }
            if data.starts_with("tagv:") {
                if data.ends_with(":yes") {
                    return (ButtonRole::Confirm, Some("vote_yes"));
                }
                if data.ends_with(":no") {
                    return (ButtonRole::Destructive, Some("vote_no"));
                }
                if data.ends_with(":cancel") {
                    return (ButtonRole::Destructive, Some("cancel"));
                }
                return (ButtonRole::Neutral, None);
            }
            if data == "nm:start" {
                return (ButtonRole::Confirm, Some("start"));
            }
            if data == "nm:stop" {
                return (ButtonRole::Destructive, Some("stop"));
            }
            if data.starts_with("taboo:") {
                if data.ends_with(":join") {
                    return (ButtonRole::Confirm, Some("join"));
                }
                if data.ends_with(":cancel") {
                    return (ButtonRole::Destructive, Some("stop"));
                }
                return (ButtonRole::Neutral, None);
            }
            if data == "md:v:1" {
                return (ButtonRole::Confirm, Some("vote_yes"));
            }
            if data == "md:v:-1" {
                return (ButtonRole::Destructive, Some("vote_no"));
            }
            if data == "dg:reg" || data == "dg:eph_reg" || data.starts_with("dg:eph_reg:") {
                return (ButtonRole::Confirm, Some("join"));
            }
            if data == "dg:eph_hide" || data.starts_with("dg:eph_hide:") {
                return (ButtonRole::Neutral, None);
            }
            if data == "fm:all" {
                return (ButtonRole::Destructive, Some("delete"));
            }
            if data.starts_with("qset:") && data.ends_with(":reset") {
                return (ButtonRole::Destructive, Some("reset"));
            }
            if data.starts_with("cfg:") {
                if data.contains(":priv:purge") {
                    return (ButtonRole::Destructive, Some("delete"));
                }
                if data.contains(":done:") {
                    return (ButtonRole::Confirm, Some("done"));
                }
                if data.contains(":quotes:preview") {
                    return (ButtonRole::Primary, Some("preview"));
                }
                return (ButtonRole::Neutral, None);
            }

            // Primary CTAs
            if data.starts_with("sh:") {
                return (ButtonRole::Primary, Some("share"));
            }
            if data == "hrun:app" {
                return (ButtonRole::Primary, Some("app"));
            }
            if data.starts_with("qpack:new:") || data.starts_with("qpack:import:") {
                return (ButtonRole::Primary, Some("pack"));
            }
            if data == "qt:done" || (data.starts_with("qt:") && data.ends_with(":done")) {
                return (ButtonRole::Confirm, Some("done"));
            }
            if data == "qt:v" || (data.starts_with("qt:") && data.ends_with(":v")) {
                // Keep quote sticker pack button neutral in groups to avoid a blue CTA under
                // every sticker; highlight it only in private chats.
                let role = if is_group {
                    ButtonRole::Neutral
                } else {
                    ButtonRole::Primary
                };
                return (role, Some("pack"));
            }

            // Active tabs (`• ...` prefix on stats/daily/taboo/qtop/mat selectors)
            if text.starts_with("• ")
                && (data.starts_with("st:")
                    || data.starts_with("tp:")
                    || data.starts_with("daystats:")
                    || data.starts_with("wt:")
                    || data.starts_with("qtop:")
                    || data.starts_with("mat:"))
            {
                return (ButtonRole::ActiveTab, None);
            }

            return (ButtonRole::Neutral, None);
        }

        // Bot API 10.x disabled buttons (active tabs, boundary arrows, static indicators)
        if button.get("disabled").is_some() {
            if text.starts_with("• ") {
                return (ButtonRole::ActiveTab, None);
            }
            return (ButtonRole::Neutral, None);
        }

        // Bot API 7.11+ copy_text buttons
        if button.get("copy_text").is_some() {
            return (ButtonRole::Neutral, Some("copy"));
        }

        // URL buttons (Mini App launches, DM settings bridge, add-to-group CTA)
        if let Some(url) = button.get("url").and_then(Value::as_str) {
            if url.contains("startgroup=") {
                return (ButtonRole::Primary, Some("add_group"));
            }
            if url.contains("start=cfg_") {
                return (ButtonRole::Primary, Some("settings"));
            }
            if url.contains("startapp=") || url.ends_with("/app") {
                return (ButtonRole::Primary, Some("app"));
            }
        }

        (ButtonRole::Neutral, None)
    }
}

impl ButtonPolicy for SlovobotButtonPolicy {
    fn button_appearance(&self, button: &Value, is_group: bool) -> ButtonAppearance {
        let (role, icon_key) = Self::classify(button, is_group);
        self.theme.resolve(role, icon_key)
    }

    fn icons_enabled(&self) -> bool {
        self.theme.has_icons()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tg_raw::{ButtonPolicy, ButtonStyle, ButtonStylePreset, ButtonTheme};

    use super::SlovobotButtonPolicy;

    #[test]
    fn default_theme_maps_all_semantic_roles() {
        let policy = SlovobotButtonPolicy::new(ButtonTheme::default());

        assert_eq!(
            policy
                .button_appearance(&json!({"text": "Удалить", "callback_data": "del:1"}), true)
                .style,
            Some(ButtonStyle::Danger)
        );
        assert_eq!(
            policy
                .button_appearance(&json!({"text": "За", "callback_data": "tagv:1:yes"}), true)
                .style,
            Some(ButtonStyle::Success)
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "Против", "callback_data": "tagv:1:no"}),
                    true
                )
                .style,
            Some(ButtonStyle::Danger)
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "Отказаться", "callback_data": "tagv:1:veto"}),
                    true
                )
                .style,
            None
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "Показать", "callback_data": "sh:abc"}),
                    true
                )
                .style,
            Some(ButtonStyle::Primary)
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "• 7 дней", "callback_data": "st:7d:ov"}),
                    true
                )
                .style,
            Some(ButtonStyle::Primary)
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "30 дней", "callback_data": "st:30d:ov"}),
                    true
                )
                .style,
            None
        );
        // Quote "В пак" is neutral in groups, primary in DM.
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "📌 В пак (0/5)", "callback_data": "qt:10:v"}),
                    true
                )
                .style,
            None
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "📌 В пак (0/5)", "callback_data": "qt:10:v"}),
                    false
                )
                .style,
            Some(ButtonStyle::Primary)
        );
        // Mini App URL is primary, project website URL stays neutral.
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "🚀 Открыть App", "url": "https://t.me/bot?startapp=abc"}),
                    true
                )
                .style,
            Some(ButtonStyle::Primary)
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "🌐 Сайт проекта", "url": "https://websanya.github.io/slovobot-pro/"}),
                    false
                )
                .style,
            None
        );
    }

    #[test]
    fn off_preset_and_role_overrides_are_respected() {
        let off = SlovobotButtonPolicy::new(ButtonTheme {
            style_preset: ButtonStylePreset::Off,
            ..ButtonTheme::default()
        });
        assert_eq!(
            off.button_appearance(&json!({"text": "Удалить", "callback_data": "del:1"}), true)
                .style,
            None
        );

        let mut custom = ButtonTheme::default();
        custom
            .roles
            .insert("destructive".to_owned(), "primary".to_owned());
        custom
            .icons
            .insert("share".to_owned(), "5368324170671202286".to_owned());
        let policy = SlovobotButtonPolicy::new(custom);
        assert_eq!(
            policy
                .button_appearance(&json!({"text": "Удалить", "callback_data": "del:1"}), true)
                .style,
            Some(ButtonStyle::Primary)
        );
        let share = policy.button_appearance(
            &json!({"text": "📢 Показать", "callback_data": "sh:1"}),
            true,
        );
        assert_eq!(
            share.icon_custom_emoji_id.as_deref(),
            Some("5368324170671202286")
        );
        assert!(policy.icons_enabled());
    }

    #[test]
    fn daily_ephemeral_callback_data_is_typed_by_role() {
        let policy = SlovobotButtonPolicy::new(ButtonTheme::default());
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "🙋 Участвовать", "callback_data": "dg:eph_reg:12345"}),
                    true
                )
                .style,
            Some(ButtonStyle::Success)
        );
        assert_eq!(
            policy
                .button_appearance(&json!({"text": "✅", "callback_data": "md:v:1"}), true)
                .style,
            Some(ButtonStyle::Success)
        );
        assert_eq!(
            policy
                .button_appearance(
                    &json!({"text": "Скрыть", "callback_data": "dg:eph_hide:12345"}),
                    true
                )
                .style,
            None
        );
    }
}
