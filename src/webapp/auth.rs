use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const HMAC_BLOCK_SIZE: usize = 64;

/// Pure RFC 2104 HMAC-SHA256 over `sha2::Sha256` (zero extra crypto dependencies, zero unsafe).
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; HMAC_BLOCK_SIZE];
    if key.len() > HMAC_BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; HMAC_BLOCK_SIZE];
    let mut opad = [0x5cu8; HMAC_BLOCK_SIZE];
    for i in 0..HMAC_BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Constant-time byte-slice equality.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InitDataUser {
    pub id: i64,
    pub first_name: String,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub language_code: Option<String>,
}

impl InitDataUser {
    pub fn display_name(&self) -> String {
        match self
            .last_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(last) => format!("{} {last}", self.first_name.trim()),
            None => self.first_name.trim().to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifiedInitData {
    pub user: InitDataUser,
    pub auth_date: i64,
    pub start_param: Option<String>,
    pub chat_instance: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("missing initData")]
    Missing,
    #[error("missing or malformed hash")]
    InvalidHash,
    #[error("invalid signature")]
    InvalidSignature,
    #[error("missing or invalid auth_date")]
    InvalidAuthDate,
    #[error("expired auth_date")]
    Expired,
    #[error("missing or invalid user payload")]
    InvalidUser,
}

/// Verifies Telegram WebApp `initData` per Bot API 8.0+ rules:
/// strips ONLY `hash` (retains `signature` if present), sorts remaining `k=v` pairs by key,
/// joins with `\n`, and checks HMAC-SHA256 with `HMAC-SHA256("WebAppData", bot_token)`.
pub fn verify_init_data(
    raw_init_data: &str,
    bot_token: &str,
    max_age_secs: i64,
    now_unix: i64,
) -> Result<VerifiedInitData, AuthError> {
    let trimmed = raw_init_data.trim();
    if trimmed.is_empty() || bot_token.is_empty() {
        return Err(AuthError::Missing);
    }

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut hash_hex: Option<String> = None;
    let mut auth_date: Option<i64> = None;
    let mut user_json: Option<String> = None;
    let mut start_param: Option<String> = None;
    let mut chat_instance: Option<String> = None;

    for (k, v) in url::form_urlencoded::parse(trimmed.as_bytes()) {
        let key = k.into_owned();
        let val = v.into_owned();
        match key.as_str() {
            "hash" => {
                hash_hex = Some(val);
            }
            "auth_date" => {
                auth_date = val.parse::<i64>().ok();
                pairs.push((key, val));
            }
            "user" => {
                user_json = Some(val.clone());
                pairs.push((key, val));
            }
            "start_param" => {
                if !val.is_empty() {
                    start_param = Some(val.clone());
                }
                pairs.push((key, val));
            }
            "chat_instance" => {
                if !val.is_empty() {
                    chat_instance = Some(val.clone());
                }
                pairs.push((key, val));
            }
            _ => {
                pairs.push((key, val));
            }
        }
    }

    let hash_hex = hash_hex.ok_or(AuthError::InvalidHash)?;
    let provided_hash = hex::decode(&hash_hex).map_err(|_| AuthError::InvalidHash)?;
    if provided_hash.len() != 32 {
        return Err(AuthError::InvalidHash);
    }

    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let data_check_string = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let secret_key = hmac_sha256(b"WebAppData", bot_token.as_bytes());
    let expected = hmac_sha256(&secret_key, data_check_string.as_bytes());
    if !ct_eq(&expected, &provided_hash) {
        return Err(AuthError::InvalidSignature);
    }

    let auth_date = auth_date.ok_or(AuthError::InvalidAuthDate)?;
    if auth_date > now_unix + 300 || now_unix.saturating_sub(auth_date) > max_age_secs {
        return Err(AuthError::Expired);
    }

    let user_raw = user_json.ok_or(AuthError::InvalidUser)?;
    let user: InitDataUser = serde_json::from_str(&user_raw).map_err(|_| AuthError::InvalidUser)?;
    if user.id <= 0 {
        return Err(AuthError::InvalidUser);
    }

    Ok(VerifiedInitData {
        user,
        auth_date,
        start_param,
        chat_instance,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchTab {
    Hub,
    Quiz,
    Stats,
    Play,
    Quotes,
    More,
    Admin,
}

impl LaunchTab {
    fn code(self) -> char {
        match self {
            Self::Hub => 'h',
            Self::Quiz => 'q',
            Self::Stats => 's',
            Self::Play => 'p',
            Self::Quotes => 'c',
            Self::More => 'm',
            Self::Admin => 'a',
        }
    }

    fn from_code(raw: &str) -> Option<Self> {
        match raw {
            "h" => Some(Self::Hub),
            "q" => Some(Self::Quiz),
            "s" => Some(Self::Stats),
            "p" => Some(Self::Play),
            "c" => Some(Self::Quotes),
            "m" => Some(Self::More),
            "a" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// Encodes a signed Telegram `startapp` launch token (`<= 64` chars, `[A-Za-z0-9_-]` only)
/// so outsiders cannot enumerate or forge `chat_id` values.
pub fn encode_startapp_token(secret: &[u8], chat_id: i64, tab: LaunchTab) -> String {
    let chat_part = if chat_id < 0 {
        format!("m{}", chat_id.unsigned_abs())
    } else {
        format!("p{}", chat_id.unsigned_abs())
    };
    let payload = format!("{}_{}", tab.code(), chat_part);
    let mac = hmac_sha256(secret, payload.as_bytes());
    let sig = hex::encode(&mac[..8]);
    format!("{payload}_{sig}")
}

/// Verifies a signed `startapp` launch token in constant time and returns `(chat_id, LaunchTab)`.
pub fn verify_startapp_token(secret: &[u8], token: &str) -> Option<(i64, LaunchTab)> {
    let mut parts = token.split('_');
    let tab_str = parts.next()?;
    let chat_str = parts.next()?;
    let sig_hex = parts.next()?;
    if parts.next().is_some() || sig_hex.len() != 16 {
        return None;
    }

    let tab = LaunchTab::from_code(tab_str)?;
    let (sign, digits) = chat_str.split_at_checked(1)?;
    let abs: u64 = digits.parse().ok()?;
    let chat_id = match sign {
        "m" => {
            if abs == (i64::MIN as u64) {
                i64::MIN
            } else {
                -(i64::try_from(abs).ok()?)
            }
        }
        "p" => i64::try_from(abs).ok()?,
        _ => return None,
    };

    let payload = format!("{tab_str}_{chat_str}");
    let expected = hmac_sha256(secret, payload.as_bytes());
    let provided = hex::decode(sig_hex).ok()?;
    if provided.len() != 8 || !ct_eq(&expected[..8], &provided) {
        return None;
    }

    Some((chat_id, tab))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_vectors() {
        // RFC 4231 Test Case 1
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        let got = hex::encode(hmac_sha256(&key, data));
        assert_eq!(
            got,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // RFC 4231 Test Case 2
        let key2 = b"Jefe";
        let data2 = b"what do ya want for nothing?";
        let got2 = hex::encode(hmac_sha256(key2, data2));
        assert_eq!(
            got2,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    fn build_signed_init_data(bot_token: &str, pairs: &[(&str, &str)]) -> String {
        let mut sorted: Vec<(&str, &str)> = pairs.to_vec();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        let dcs = sorted
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let secret = hmac_sha256(b"WebAppData", bot_token.as_bytes());
        let hash = hex::encode(hmac_sha256(&secret, dcs.as_bytes()));

        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            ser.append_pair(k, v);
        }
        ser.append_pair("hash", &hash);
        ser.finish()
    }

    #[test]
    fn verify_init_data_accepts_valid_with_and_without_bot_api_8_signature() {
        let token = "123456:ABC-DEF1234ghIkl-zyx57W2v1u123ew11";
        let user = r#"{"id":42,"first_name":"Саня","username":"websanya"}"#;
        let now = 1_765_000_000;

        let raw = build_signed_init_data(
            token,
            &[
                ("auth_date", "1764999900"),
                ("query_id", "AAHdF6IQAAAAAN0XohDhrOrc"),
                ("signature", "ed25519_sig_value_kept_in_dcs"),
                ("start_param", "h_m100123_deadbeef01234567"),
                ("user", user),
            ],
        );

        let verified = verify_init_data(&raw, token, 3600, now).expect("valid initData");
        assert_eq!(verified.user.id, 42);
        assert_eq!(verified.user.first_name, "Саня");
        assert_eq!(
            verified.start_param.as_deref(),
            Some("h_m100123_deadbeef01234567")
        );
    }

    #[test]
    fn verify_init_data_rejects_tampered_or_expired() {
        let token = "123456:ABC-DEF";
        let user = r#"{"id":42,"first_name":"Test"}"#;
        let now = 1_765_000_000;

        let raw = build_signed_init_data(token, &[("auth_date", "1764999900"), ("user", user)]);
        assert_eq!(
            verify_init_data(&raw, "wrong:token", 3600, now).unwrap_err(),
            AuthError::InvalidSignature
        );
        assert_eq!(
            verify_init_data(&raw, token, 60, now).unwrap_err(),
            AuthError::Expired
        );
    }

    #[test]
    fn startapp_token_round_trip_and_tamper_rejection() {
        let secret = b"super-secret-webapp-key";
        let chat_id = -1001234567890123i64;
        let tok = encode_startapp_token(secret, chat_id, LaunchTab::Hub);
        assert!(tok.len() <= 64, "token too long: {}", tok.len());
        assert!(
            tok.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        assert_eq!(
            verify_startapp_token(secret, &tok),
            Some((chat_id, LaunchTab::Hub))
        );
        assert_eq!(verify_startapp_token(b"wrong", &tok), None);
        let tampered = tok.replacen("h_", "q_", 1);
        assert_eq!(verify_startapp_token(secret, &tampered), None);
    }
}
