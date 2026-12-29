//! The server's JSON configuration and the checks it gets at startup.

use crate::app::now_ms;
use crate::game::{self, Week};
use crate::store::Error;
use crate::{admin, oauth, privacy};
use chrono::Datelike;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Deserialize, Clone, Default)]
pub(crate) struct UserConfig {
    pub(crate) display: Option<String>,
    pub(crate) ntfy_topic: Option<String>,
    /// A token from before players had accounts. The server no longer signs anyone in with
    /// it and refuses to start while one is set; only `ankiquest-admin adopt-players` reads it,
    /// to make the player an account that keeps it, so their devices stay signed in.
    token: Option<String>,
    token_file: Option<PathBuf>,
}

impl UserConfig {
    /// Whether the configuration gives this player a token, inline or as a file.
    fn has_token(&self) -> bool {
        self.token.is_some() || self.token_file.is_some()
    }
}

#[derive(Deserialize, Clone)]
pub(crate) struct Config {
    #[serde(default = "default_addr")]
    pub(crate) addr: String,
    pub(crate) sync_base: Option<PathBuf>,
    #[serde(default = "default_state")]
    pub(crate) state_dir: PathBuf,
    pub(crate) ntfy: Option<String>,
    pub(crate) public_url: Option<String>,
    #[serde(default)]
    pub(crate) private_site: bool,
    pub(crate) site_password_file: Option<PathBuf>,
    #[serde(default)]
    pub(crate) site_trust_proxy: bool,
    #[serde(default = "default_week_timezone")]
    pub(crate) week_timezone: String,
    #[serde(default = "default_week_rollover_hour")]
    pub(crate) week_rollover_hour: u32,
    #[serde(default)]
    pub(crate) competition_start_date: Option<String>,
    #[serde(default)]
    pub(crate) review_weighting: game::ReviewWeighting,
    #[serde(default = "default_log_retention_days")]
    pub(crate) log_retention_days: u32,
    /// Review minutes a day needs to count toward the streak; 0 lets any review count.
    #[serde(default)]
    pub(crate) streak_minutes: u32,
    /// Days a device may go unused before it is signed out; 0 keeps it signed in forever.
    #[serde(default)]
    pub(crate) device_idle_days: u32,
    #[serde(default)]
    pub(crate) users: HashMap<String, UserConfig>,
    /// The removed switch for players signing in with a token from the configuration; still
    /// read, so a configuration that sets it is told what to do instead of starting.
    #[serde(default)]
    configured_tokens: Option<serde_json::Value>,
    /// Lets anyone create an account with a username and password.
    #[serde(default)]
    pub(crate) registration: bool,
    /// Whether players accept the terms of use ([`crate::terms`]). While off, the page and its
    /// routes answer 404 and the capability is absent.
    #[serde(default)]
    pub(crate) terms: bool,
    /// Whether players can donate their review data. While off, every donation route
    /// answers 404, the capability is absent and the privacy page says nothing about it.
    #[serde(default)]
    pub(crate) donations: bool,
    /// Total logical bytes for donations, including reservations and orphaned files.
    #[serde(default = "default_donation_storage_limit_bytes")]
    pub(crate) donation_storage_limit_bytes: u64,
    /// Whether new donations may also come from devices that aren't signed in. Needs
    /// `donations`. Retracting such a donation keeps working while this is off.
    #[serde(default)]
    pub(crate) donations_without_account: bool,
    /// The part of `donation_storage_limit_bytes` those donations may use.
    #[serde(default = "default_donations_without_account_limit_bytes")]
    pub(crate) donations_without_account_limit_bytes: u64,
    /// The Unix socket of a donation store (`ankiquest donation-store`) that keeps the
    /// donated files instead of this server's state directory. The store enforces its own
    /// storage limit; `donation_storage_limit_bytes` then applies there.
    #[serde(default)]
    pub(crate) donation_store: Option<std::path::PathBuf>,
    /// Players who can open the dev console: announcements, statistics and recent errors.
    #[serde(default)]
    pub(crate) devs: Vec<String>,
    /// Who runs this server, for the privacy notice.
    #[serde(default)]
    pub(crate) privacy: privacy::Notice,
    /// Sign-in with Google, GitHub and GitLab, each off until configured.
    #[serde(default)]
    pub(crate) oauth: oauth::Settings,
    /// A daily email to the operators when new player reports came in. Off until set.
    #[serde(default)]
    pub(crate) report_email: Option<crate::reports::email::Settings>,
}

fn default_donation_storage_limit_bytes() -> u64 {
    10 * 1024 * 1024 * 1024
}

fn default_donations_without_account_limit_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}

fn default_log_retention_days() -> u32 {
    admin::DEFAULT_LOG_RETENTION_DAYS
}

fn default_week_timezone() -> String {
    "UTC".into()
}

fn default_week_rollover_hour() -> u32 {
    Week::RESET_HOUR
}

fn default_addr() -> String {
    "127.0.0.1:8097".into()
}

fn default_state() -> PathBuf {
    "state".into()
}

impl Config {
    pub(crate) fn settings(&self) -> admin::Settings {
        admin::Settings {
            review_weighting: self.review_weighting,
            log_retention_days: self.log_retention_days,
            streak_minutes: self.streak_minutes,
        }
    }

    /// Reads the configuration at `path`.
    pub(crate) fn read(path: &str) -> Result<Self, Error> {
        Ok(serde_json::from_slice(
            &std::fs::read(path).map_err(|e| format!("cannot read config {path}: {e}"))?,
        )?)
    }

    /// Refuses to serve while a player still has a `token` or `token_file`: players sign in
    /// with accounts only, and the operator turns those players into accounts first.
    pub(crate) fn refuse_configured_tokens(&self) -> Result<(), Error> {
        let named = self.token_players();
        if named.is_empty() {
            if self.configured_tokens.is_some() {
                return Err(
                    "configured_tokens is gone: players sign in with accounts only. \
                     remove it from the configuration and start again"
                        .into(),
                );
            }
            return Ok(());
        }
        Err(format!(
            "users {} still have a token in the configuration, and the server no longer signs \
             anyone in with one. run `ankiquest-admin adopt-players` to make them accounts that \
             keep their token, so their devices stay signed in; give each a password with \
             `ankiquest-admin set-password <user>` (or let them link a sign-in provider); then \
             remove every token and token_file, and configured_tokens (NixOS: tokenFile and \
             configuredTokens), and start again",
            named.join(", ")
        )
        .into())
    }

    /// Each player with a nonempty token in the configuration, for `adopt-players`, after
    /// [`Config::load_tokens`].
    pub(crate) fn adoptable(&self) -> impl Iterator<Item = (&str, Option<&str>, &str)> {
        self.users.iter().filter_map(|(name, user)| {
            let token = user
                .token
                .as_deref()
                .filter(|token| !token.trim().is_empty())?;
            Some((name.as_str(), user.display.as_deref(), token))
        })
    }

    /// Players the configuration gives a token, inline or as a file, whether loaded or not.
    pub(crate) fn token_players(&self) -> Vec<String> {
        let mut players: Vec<String> = self
            .users
            .iter()
            .filter(|(_, user)| user.has_token())
            .map(|(name, _)| name.clone())
            .collect();
        players.sort_unstable();
        players
    }

    /// Drops every configured token, as removing them from the file after `adopt-players`.
    #[cfg(test)]
    pub(crate) fn forget_tokens(&mut self) {
        for user in self.users.values_mut() {
            user.token = None;
            user.token_file = None;
        }
    }

    /// Rejects a competition start outside 1970 to today.
    pub(crate) fn check(&self) -> Result<(), Error> {
        if let Some(date) = &self.competition_start_date {
            let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .map_err(|_| "competition_start_date must be YYYY-MM-DD")?;
            if date.year() < 1970
                || date
                    > chrono::DateTime::from_timestamp_millis(now_ms())
                        .unwrap()
                        .date_naive()
            {
                return Err("competition_start_date must be between 1970 and today".into());
            }
        }
        Ok(())
    }

    /// Reads each `token_file` into its user's token.
    pub(crate) fn load_tokens(&mut self) -> Result<(), Error> {
        for (name, user) in &mut self.users {
            if let Some(file) = &user.token_file {
                let token = std::fs::read_to_string(file)
                    .map_err(|e| format!("cannot read token for {name}: {e}"))?;
                user.token = Some(token.trim().to_string());
            }
        }
        Ok(())
    }

    /// The competition week from `week_timezone` and `week_rollover_hour`.
    pub(crate) fn week(&self) -> Result<Week, Error> {
        let week = Week {
            tz: self
                .week_timezone
                .parse()
                .map_err(|e| format!("week_timezone {:?}: {e}", self.week_timezone))?,
            rollover_hour: self.week_rollover_hour,
        };
        if week.rollover_hour > 23 {
            return Err("week_rollover_hour must be between 0 and 23".into());
        }
        Ok(week)
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn a_config_with_the_removed_remind_hour_still_loads() {
        let config: Config = serde_json::from_str(r#"{"remind_hour": 20}"#).unwrap();
        assert!(config.check().is_ok());
    }

    /// Reads `json` as a configuration file, the way the server starts.
    fn read(json: serde_json::Value) -> Result<Config, String> {
        let (store, dir) = crate::test_support::temporary_store();
        let path = dir.join("config.json");
        std::fs::write(&path, json.to_string()).unwrap();
        let config = Config::read(path.to_str().unwrap()).map_err(|e| e.to_string());
        crate::test_support::cleanup(store, dir);
        config
    }

    #[test]
    fn a_configured_token_stops_the_server_and_names_the_way_out() {
        for user in [
            serde_json::json!({"token": "hill-secret"}),
            serde_json::json!({"token_file": "hill.token"}),
        ] {
            for opt_in in ["enabled", "disabled"] {
                let config = read(serde_json::json!({
                    "configured_tokens": opt_in,
                    "users": {"hill": user}
                }))
                .expect("admin commands still read it");
                let error = config.refuse_configured_tokens().unwrap_err().to_string();
                for named in ["hill", "adopt-players", "set-password"] {
                    assert!(error.contains(named), "{named}: {error}");
                }
            }
        }
    }

    #[test]
    fn the_removed_switch_alone_stops_the_server() {
        let config = read(serde_json::json!({"configured_tokens": "disabled"})).unwrap();
        let error = config.refuse_configured_tokens().unwrap_err().to_string();
        assert!(error.contains("configured_tokens"), "{error}");
    }

    #[test]
    fn players_without_tokens_still_load() {
        let config = read(serde_json::json!({
            "users": {"hill": {"display": "Hill", "ntfy_topic": "hill-topic"}}
        }))
        .unwrap();
        assert!(config.refuse_configured_tokens().is_ok());
    }
}
