//! What OpenCode's own records say about recent use: how much, with which models, and what went wrong.

use crate::core::{e, has_table, Res};
use chrono::{Days, Local, NaiveDate, TimeZone};
use rusqlite::Connection;
use std::collections::BTreeMap;

const DAY: i64 = 86_400_000;
pub const DAYS: u64 = 14;

#[derive(Debug, Clone, PartialEq)]
pub struct Trouble {
    pub title: &'static str,
    pub advice: &'static str,
    pub model: String,
    pub count: usize,
    pub last: i64,
    /// The same model answered again afterwards.
    pub over: bool,
}

#[derive(Debug, Default)]
pub struct Model {
    pub name: String,
    pub answers: usize,
    pub failed: usize,
}

/// How many free answers OpenCode gave before each past limit.
#[derive(Debug, Default)]
pub struct Free {
    pub today: usize,
    /// Lowest, highest, and how many limits were seen. One limit says too little.
    pub range: Option<(usize, usize, usize)>,
    /// When the next free day starts, once a limit has shown it.
    pub refill: Option<i64>,
}

#[derive(Debug, Default)]
pub struct Usage {
    /// Oldest first, today last.
    pub days: Vec<(NaiveDate, usize)>,
    pub models: Vec<Model>,
    pub troubles: Vec<Trouble>,
    pub free: Free,
}

struct Answer {
    at: i64,
    provider: String,
    model: String,
    error: Option<(String, String)>,
    /// When the free limit ends, if this is that error.
    ends: Option<i64>,
}

/// Error texts can hold keys and addresses, so only these explanations are ever shown.
fn explain(kind: &str, message: &str) -> Option<(&'static str, &'static str)> {
    let m = message.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| m.contains(w));
    Some(if kind.contains("abort") || kind == "MessageAbortedError" {
        return None;
    } else if kind == "provider.free-limit" || has(&["freeusagelimit"]) {
        ("Free usage limit", "Wait until it ends, or pick a model from another provider.")
    } else if has(&["no longer supports free"]) {
        ("OpenCode is too old for free models", "Update OpenCode to the latest version.")
    } else if has(&["maximum input", "context length", "context window", "too many tokens", "prompt is too long"]) || kind.contains("context") {
        ("The chat is too long for this model", "Run /compact in the chat, start a new one, or pick a model with a larger context.")
    } else if has(&["allowance", "billing", "credit", "quota", "upgrade your plan", "needs the"]) {
        ("Your plan with this provider does not cover it", "Check your plan or balance on the provider's website, or pick another model.")
    } else if has(&["unknown model", "invalid model", "model not found", "model_not_found"]) {
        ("This model does not exist any more", "Pick another model; providers rename and remove them.")
    } else if kind.contains("auth") || has(&["unauthorized", "invalid api key", "401", "forbidden"]) {
        ("The provider did not accept your login", "Connect this provider again in OpenCode.")
    } else if kind == "provider.rate-limit" || has(&["rate limit", "overloaded", "too many requests"]) {
        ("The provider was too busy", "Wait a minute and try again, or pick another model.")
    } else if kind == "provider.transport" || has(&["cannot connect", "timeout", "econn", "connection", "network"]) {
        ("The connection failed", "Check your internet or VPN. For a model on your own network, check that its server is on.")
    } else if kind == "provider.internal" || kind == "provider.invalid-output" || has(&["unavailable", "server_error"]) {
        ("The provider had a fault", "Nothing is wrong on your side. Try again later, or pick another model.")
    } else if kind == "provider.invalid-request" {
        ("The model refused the chat's format", "This can happen after switching models mid-chat. Start a new chat, or switch back.")
    } else {
        ("Another error", "Try again, or pick another model.")
    })
}

fn answers(c: &Connection, since: i64) -> Res<Vec<Answer>> {
    let sql = if has_table(c, "session_message") {
        "SELECT time_created, data->>'$.model.providerID', data->>'$.model.id', data->>'$.error.type', data->>'$.error.message',
         time_updated + (data->>'$.error.retryAfterMs')
         FROM session_message WHERE type='assistant' AND time_created>? ORDER BY time_created"
    } else {
        "SELECT time_created, data->>'$.providerID', data->>'$.modelID', data->>'$.error.name', data->>'$.error.data.message', NULL
         FROM message WHERE time_created>? AND data->>'$.role'='assistant' ORDER BY time_created"
    };
    let mut q = c.prepare(sql).map_err(e)?;
    let rows = q
        .query_map([since], |r| {
            let text = |i| r.get::<_, Option<String>>(i).map(Option::unwrap_or_default);
            let error = r.get::<_, Option<String>>(3)?;
            let free = error.as_deref() == Some("provider.free-limit");
            Ok(Answer {
                at: r.get(0)?,
                provider: text(1)?,
                model: text(2)?,
                error: error.map(|k| Ok::<_, rusqlite::Error>((k, text(4)?))).transpose()?,
                ends: if free { r.get(5)? } else { None },
            })
        })
        .map_err(e)?;
    rows.collect::<Result<_, _>>().map_err(e)
}

fn free(all: &[Answer], now: i64, midnight: i64) -> Free {
    let mut limits: BTreeMap<i64, i64> = BTreeMap::new();
    for a in all {
        if let Some(end) = a.ends {
            // The same limit is reported with a few seconds' difference each time.
            limits.entry((end + DAY / 48) / (DAY / 24) * (DAY / 24)).or_insert(a.at);
        }
    }
    let given = |from: i64, to: i64| all.iter().filter(|a| a.provider == "opencode" && a.error.is_none() && a.at >= from && a.at < to).count();
    let counts: Vec<usize> = limits.iter().map(|(end, hit)| given(end - DAY, *hit)).filter(|n| *n > 0).collect();
    let refill = limits.keys().last().map(|end| end + ((now - end).div_euclid(DAY) + 1) * DAY);
    Free {
        today: given(refill.map_or(midnight, |r| r - DAY), now + 1),
        range: (counts.len() > 1).then(|| (*counts.iter().min().unwrap(), *counts.iter().max().unwrap(), counts.len())),
        refill,
    }
}

pub fn read(c: &Connection, now: i64) -> Res<Usage> {
    let today = Local.timestamp_millis_opt(now).single().ok_or("The clock is not set.")?.date_naive();
    let start = |d: NaiveDate| d.and_hms_opt(0, 0, 0).and_then(|t| Local.from_local_datetime(&t).earliest()).map_or(now, |t| t.timestamp_millis());
    let mut days: Vec<(NaiveDate, usize)> = (0..DAYS).rev().map(|n| (today - Days::new(n), 0)).collect();
    let shown = start(days[0].0);
    let all = answers(c, now - 60 * DAY)?;

    let mut models: BTreeMap<String, Model> = BTreeMap::new();
    let mut troubles: Vec<Trouble> = vec![];
    for a in all.iter().filter(|a| a.at >= shown) {
        let name = format!("{}/{}", a.provider, a.model);
        let m = models.entry(name.clone()).or_insert_with(|| Model { name: name.clone(), ..Default::default() });
        match &a.error {
            None => {
                m.answers += 1;
                let date = Local.timestamp_millis_opt(a.at).single().map(|t| t.date_naive());
                if let Some(d) = days.iter_mut().find(|d| Some(d.0) == date) {
                    d.1 += 1;
                }
                troubles.iter_mut().filter(|t| t.model == name).for_each(|t| t.over = true);
            }
            Some((kind, message)) => {
                let Some((title, advice)) = explain(kind, message) else { continue };
                m.failed += 1;
                match troubles.iter_mut().find(|t| t.title == title && t.model == name) {
                    Some(t) => (t.count, t.last, t.over) = (t.count + 1, a.at, false),
                    None => troubles.push(Trouble { title, advice, model: name, count: 1, last: a.at, over: false }),
                }
            }
        }
    }
    troubles.sort_by_key(|t| std::cmp::Reverse(t.last));
    let mut models: Vec<Model> = models.into_values().collect();
    models.sort_by_key(|m| std::cmp::Reverse((m.answers, m.failed)));
    Ok(Usage { days, models, troubles, free: free(&all, now, start(today)) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tests::{msg, setup};
    use crate::core::open_ro;

    #[test]
    fn counts_answers_and_explains_errors_without_showing_their_text() {
        let p = setup("usage");
        let now = 1_700_000_000_000;
        let ok = |provider: &str| format!(r#"{{"model":{{"providerID":"{provider}","id":"m"}},"content":[]}}"#);
        let bad = |kind: &str, text: &str| format!(r#"{{"model":{{"providerID":"p","id":"m"}},"error":{{"type":"{kind}","message":"{text}"}}}}"#);
        msg(&p, "assistant", now - 5000, &ok("p"));
        msg(&p, "assistant", now - 4000, &bad("provider.error", "Your monthly allowance is used up, key sk-secret"));
        msg(&p, "assistant", now - 3000, &bad("unknown", "Input exceeds maximum input tokens"));
        msg(&p, "assistant", now - 2000, &bad("aborted", "Step interrupted"));
        msg(&p, "user", now - 1000, r#"{"text":"hi"}"#);
        let u = read(&open_ro(&p).unwrap(), now).unwrap();
        assert_eq!((u.days.len(), u.days.last().unwrap().1), (14, 1));
        assert_eq!((u.models[0].name.as_str(), u.models[0].answers, u.models[0].failed), ("p/m", 1, 2));
        assert_eq!(u.troubles.iter().map(|t| t.title).collect::<Vec<_>>(), ["The chat is too long for this model", "Your plan with this provider does not cover it"]);
        assert!(u.troubles.iter().all(|t| !t.over) && !format!("{u:?}").contains("sk-secret"));
        msg(&p, "assistant", now - 500, &ok("p"));
        assert!(read(&open_ro(&p).unwrap(), now).unwrap().troubles.iter().all(|t| t.over));

        // Without these tables there are no statistics, but the chats and repairs still show.
        rusqlite::Connection::open(p.db()).unwrap().execute_batch("DROP TABLE session_message; DROP TABLE message;").unwrap();
        assert!(crate::read_data(&p).is_ok());
        let plan = crate::doctor::examine(&p, &crate::core::tests::Fake(Default::default(), 7), |_| None);
        assert!(plan.needs_you.is_empty(), "{plan:?}");
    }

    #[test]
    fn learns_when_the_free_limit_comes_from_past_days() {
        let p = setup("free");
        let midnight = 20_000 * DAY;
        let ok = r#"{"model":{"providerID":"opencode","id":"m"},"content":[]}"#;
        let limit = |at: i64, end: i64| msg(&p, "assistant", at, &format!(r#"{{"model":{{"providerID":"opencode","id":"m"}},"error":{{"type":"provider.free-limit","retryAfterMs":{}}}}}"#, end - at));
        for (day, answers) in [(-3, 2), (-2, 5)] {
            let start = midnight + day * DAY;
            (0..answers).for_each(|n| msg(&p, "assistant", start + 1000 + n, ok));
            limit(start + 5000, start + DAY + 400);
            limit(start + 9000, start + DAY - 700);
        }
        (0..3).for_each(|n| msg(&p, "assistant", midnight + 1000 + n, ok));
        let f = read(&open_ro(&p).unwrap(), midnight + DAY / 2).unwrap().free;
        assert_eq!((f.today, f.range, f.refill), (3, Some((2, 5, 2)), Some(midnight + DAY)));
    }
}
