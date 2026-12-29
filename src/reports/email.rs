//! A daily email to the operators when new reports came in, sent with Cloudflare Email
//! Sending. It says how many and where to read them, nothing about the reports themselves.
//! Off until `report_email` is configured.

use crate::game::DAY_MS;
use crate::store::Error;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

pub(crate) const API: &str = "https://api.cloudflare.com/client/v4";
const HOUR_MS: i64 = 3_600_000;
/// A failed send waits this long before the next try, so an outage costs one log line an hour.
const RETRY_MS: i64 = HOUR_MS;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Email Sending takes at most 50 recipients a message.
const MAX_RECIPIENTS: usize = 50;

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    /// Who gets the email. On the Workers Free plan, only verified destination addresses.
    pub(crate) to: Vec<String>,
    /// The sender, on a domain onboarded to Email Sending.
    pub(crate) from: String,
    /// The Cloudflare account that sends it.
    pub(crate) account_id: String,
    /// A file with an API token that may send email ("Email Sending: Edit").
    pub(crate) token_file: PathBuf,
    /// The UTC hour from which the day's email goes out.
    #[serde(default = "default_hour")]
    pub(crate) hour_utc: u32,
    /// Read from `token_file` at startup.
    #[serde(skip)]
    token: String,
}

fn default_hour() -> u32 {
    8
}

/// An address with one `@`, something on both sides, and nothing that could start a header.
fn plain_address(address: &str) -> bool {
    let mut parts = address.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !address
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | '"'))
}

impl Settings {
    /// Checks the settings and reads the token, so a mistake stops the server at startup.
    pub(crate) fn load(&mut self) -> Result<(), Error> {
        if self.to.is_empty() || self.to.len() > MAX_RECIPIENTS {
            return Err(format!("report_email.to needs 1 to {MAX_RECIPIENTS} addresses").into());
        }
        if let Some(bad) = self.to.iter().find(|to| !plain_address(to)) {
            return Err(format!("report_email.to has an invalid address: {bad:?}").into());
        }
        if !plain_address(&self.from) {
            return Err("report_email.from must be an email address".into());
        }
        if self.account_id.is_empty() || !self.account_id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("report_email.account_id must be a Cloudflare account id".into());
        }
        if self.hour_utc > 23 {
            return Err("report_email.hour_utc must be between 0 and 23".into());
        }
        let token = std::fs::read_to_string(&self.token_file)
            .map_err(|e| format!("cannot read report_email.token_file: {e}"))?;
        self.token = token.trim().to_string();
        if self.token.is_empty() {
            return Err("report_email.token_file is empty".into());
        }
        Ok(())
    }
}

pub(crate) fn initialize(conn: &Connection) -> Result<(), crate::Error> {
    // One row: the last report counted, the last UTC day checked, and when a failed send may
    // try again. Report ids only grow, so a withdrawn or expired report changes nothing here.
    conn.execute_batch(
        "create table if not exists report_email (
             id integer primary key check (id = 1),
             last_report integer not null,
             last_day integer not null,
             retry_at integer not null
         ) strict;",
    )?;
    Ok(())
}

/// What today's check found: `count` open reports newer than the last email, up to `upto`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Due {
    pub(crate) count: i64,
    upto: i64,
    day: i64,
}

/// Today's check, once `hour_utc` has passed and unless it already ran or a failed send waits.
pub(crate) fn due(conn: &Connection, hour_utc: u32, now: i64) -> rusqlite::Result<Option<Due>> {
    let day = now.div_euclid(DAY_MS);
    if now.rem_euclid(DAY_MS) < i64::from(hour_utc) * HOUR_MS {
        return Ok(None);
    }
    let (last_report, last_day, retry_at) = conn
        .query_row(
            "select last_report, last_day, retry_at from report_email where id = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get(2)?)),
        )
        .optional()?
        .unwrap_or((0, i64::MIN, 0));
    if last_day >= day || now < retry_at {
        return Ok(None);
    }
    let (count, upto) = conn.query_row(
        "select (select count(*) from abuse_reports where id > ?1 and resolved is null),
                max(?1, coalesce((select max(id) from abuse_reports), ?1))",
        [last_report],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Some(Due { count, upto, day }))
}

/// Marks the day as done: reports up to `due.upto` are not counted again.
pub(crate) fn record(conn: &Connection, due: &Due) -> rusqlite::Result<()> {
    conn.execute(
        "insert into report_email (id, last_report, last_day, retry_at) values (1, ?1, ?2, 0)
         on conflict(id) do update set last_report = ?1, last_day = ?2, retry_at = 0",
        params![due.upto, due.day],
    )?;
    Ok(())
}

/// Puts the next try off by [`RETRY_MS`], keeping what was counted.
pub(crate) fn defer(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "insert into report_email (id, last_report, last_day, retry_at)
         values (1, 0, ?1, ?2)
         on conflict(id) do update set retry_at = ?2",
        params![i64::MIN, now + RETRY_MS],
    )?;
    Ok(())
}

/// The subject and text: the count and the command, nothing from a report.
pub(crate) fn message(count: i64) -> (String, String) {
    let (noun, verb) = if count == 1 {
        ("report", "has")
    } else {
        ("reports", "have")
    };
    (
        format!("AnkiQuest: {count} new player {noun}"),
        format!(
            "{count} new player {noun} {verb} come in since the last email.\n\n\
             Read them on the server with: ankiquest-admin reports\n"
        ),
    )
}

/// Sends the email through the Email Sending REST API at `api`.
pub(crate) fn send(settings: &Settings, api: &str, count: i64) -> Result<(), Error> {
    let (subject, text) = message(count);
    let body = json!({
        "to": settings.to,
        "from": {"address": settings.from, "name": "AnkiQuest"},
        "subject": subject,
        "text": text,
    });
    let url = format!(
        "{}/accounts/{}/email/sending/send",
        api.trim_end_matches('/'),
        settings.account_id
    );
    let mut response = ureq::post(&url)
        .config()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .header("Authorization", &format!("Bearer {}", settings.token))
        .header("Content-Type", "application/json")
        .header("User-Agent", "AnkiQuest")
        .send(body.to_string())?;
    let status = response.status();
    let reply: Value = response
        .body_mut()
        .read_to_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    if status.is_success() && reply["success"] == true {
        return Ok(());
    }
    // Error codes and messages say what is wrong with the request, never anything secret.
    let errors: Vec<String> = reply["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|error| {
            format!(
                "{} {}",
                error["code"],
                error["message"].as_str().unwrap_or("")
            )
        })
        .collect();
    Err(format!("Email Sending answered {status}: {}", errors.join("; ")).into())
}

/// Runs today's check: sends the email when there are new reports, through `api`.
/// The store is not held while sending.
pub(crate) fn run(app: &crate::app::App, api: &str, now: i64) -> Result<(), Error> {
    let Some(settings) = &app.config.report_email else {
        return Ok(());
    };
    let Some(due) = due(&app.store.lock().unwrap().conn, settings.hour_utc, now)? else {
        return Ok(());
    };
    if due.count > 0
        && let Err(error) = send(settings, api, due.count)
    {
        defer(&app.store.lock().unwrap().conn, now)?;
        return Err(format!("report email not sent; trying again in an hour: {error}").into());
    }
    record(&app.store.lock().unwrap().conn, &due)?;
    if due.count > 0 {
        log_info!("report email sent: {} new", due.count);
    }
    Ok(())
}

#[cfg(test)]
impl Settings {
    pub(crate) fn for_test(to: &[&str]) -> Self {
        Self {
            to: to.iter().map(|to| (*to).to_string()).collect(),
            from: "reports@example.org".into(),
            account_id: "0123abcd".into(),
            token_file: PathBuf::new(),
            hour_utc: 8,
            token: "test-token".into(),
        }
    }
}

#[cfg(test)]
mod tests;
