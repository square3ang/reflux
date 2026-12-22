//! Fluxer polls. Counts omitted by the server stay hidden, including on anonymous polls.
use super::{Done, body, close, desc, error, field, footer};
use crate::i18n::t;
use crate::shell::{Intent, ShellAccess, ShellState};
use crate::theme::{Palette, font};
use crate::ui::{Checkbox, Modal};
use reflux_model::{Message, Poll, Snowflake};
use rune::{El, col, text};
use serde_json::json;

const ANSWERS: [&str; 10] = ["a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9", "a10"];

pub fn create<S: 'static>(st: &ShellState, ch: Snowflake, p: &Palette, acc: ShellAccess<S>) -> El {
    let mut items = vec![field(st, acc, "question", "", t("Question"), t("Ask a question"), p)];
    let last = ANSWERS.iter().rposition(|key| !st.form.value(key, "").is_empty()).unwrap_or(0);
    for key in ANSWERS.into_iter().take(last + 2) {
        items.push(field(st, acc, key, "", "", t("Answer"), p));
    }
    items.push(field(st, acc, "duration", "24", t("Duration (hours)"), "24", p));
    for (key, label) in [("multi", "Allow multiple answers"), ("anonymous", "Anonymous voting")] {
        let checked = st.form.data.contains_key(key);
        items.push(Checkbox::new(checked).label(t(label)).on_toggle(move |s: &mut S| {
            let data = &mut acc(s).form.data;
            if checked { data.remove(key); } else { data.insert(key.into(), json!(true)); }
        }).el(p));
    }
    if st.form.data.contains_key("anonymous") {
        items.push(desc(t("Channel settings may allow moderators to see anonymous votes."), p));
    }
    let visibility = |st: &ShellState| st.form.data.get("visibility").and_then(|v| v.as_u64())
        .unwrap_or(if st.form.data.contains_key("anonymous") { 2 } else { 0 });
    let options = [("0", t("Always show results"), None), ("1", t("Show results after voting"), None), ("2", t("Show results after the poll ends"), None)];
    items.push(crate::ui::RadioGroup::new(&options, Some(&visibility(st).to_string())).on_change(move |s: &mut S, value| {
        if let Ok(v) = value.parse::<u8>() { acc(s).form.data.insert("visibility".into(), json!(v)); }
    }).el(p));
    items.extend(error(st, p));
    let go = move |s: &mut S| {
        let sh = acc(s);
        let results = visibility(sh);
        let f = &mut sh.form;
        let question = f.value("question", "");
        let answers: Vec<_> = ANSWERS.iter().map(|k| f.value(k, "")).filter(|s| !s.trim().is_empty()).collect();
        if question.trim().is_empty() || answers.len() < 2 {
            f.error = Some(t("Enter a question and at least two answers.").into());
            return;
        }
        if question.trim().chars().count() > 300 || answers.iter().any(|a| a.trim().chars().count() > 55) {
            f.error = Some(t("Use up to 300 characters for the question and 55 per answer.").into());
            return;
        }
        let Some(hours) = f.value("duration", "24").trim().parse::<u32>().ok().filter(|h| (1..=768).contains(h)) else {
            f.error = Some(t("Enter a duration between 1 and 768 hours.").into());
            return;
        };
        let warn = crate::compose::contains_token(&question) || answers.iter().any(|a| crate::compose::contains_token(a));
        let answers: Vec<_> = answers.iter().map(|a| json!({"poll_media":{"text":a.trim()}})).collect();
        let poll = json!({"question":{"text":question.trim()}, "answers":answers, "duration":hours,
            "allow_multiselect":f.data.contains_key("multi"), "anonymous_voting":f.data.contains_key("anonymous"),
            "results_visibility":results});
        let send = move |sh: &mut ShellState| sh.social(reqwest::Method::POST, format!("/channels/{ch}/messages"), Some(json!({"poll":poll})), Done::Close);
        if warn { sh.social.token_warning = Some(Box::new(send)); } else { send(sh); }
    };
    Modal::new(t("Create poll"), close(acc)).body(col().w_full().max_h(400.0).scroll(rune::ScrollSpec { stick_bottom: false }).child(body(items))).footer(footer(st, t("Send"), false, "poll-send", acc, go, p)).el(p)
}

pub fn end<S: 'static>(st: &ShellState, channel: Snowflake, message: Snowflake, p: &Palette, acc: ShellAccess<S>) -> El {
    let go = move |s: &mut S| acc(s).social(reqwest::Method::POST, format!("/channels/{channel}/polls/{message}/expire"), None, Done::Close);
    let mut items = vec![desc(t("Voting stops right away and everyone sees the final results."), p)];
    items.extend(error(st, p));
    Modal::new(t("End poll now?"), close(acc)).body(body(items)).footer(footer(st, t("End poll"), true, "poll-end", acc, go, p)).el(p)
}

pub fn ended(poll: &Poll, now_ms: u64) -> bool {
    poll.results.as_ref().is_some_and(|r| r.is_finalized) || chrono::DateTime::parse_from_rfc3339(&poll.expiry).map_or(true, |d| d.timestamp_millis() <= now_ms as i64)
}

pub fn card<S: 'static>(st: &ShellState, m: &Message, poll: &Poll, p: &Palette, acc: ShellAccess<S>) -> El {
    let (channel, message) = (m.channel_id, m.id);
    let expiry = chrono::DateTime::parse_from_rfc3339(&poll.expiry).ok();
    let ended = ended(poll, st.now_ms);
    let counts = poll.results.as_ref().and_then(|r| r.answer_counts.as_ref());
    let selected = poll.selected();
    let mut card = col().w_full().max_w(420.0).gap(10.0).px(14.0).py(14.0).radius(10.0).fill(p.background_secondary)
        .child(text(poll.question.text.clone()).font(font(16.0, 600.0)).color(p.text_primary).wrap());
    if poll.anonymous_voting {
        card = card.child(desc(t(if poll.moderators_see_votes { "Anonymous voting · Moderators can see votes" } else { "Anonymous voting" }), p));
    }
    for a in &poll.answers {
        let id = a.answer_id;
        let mut label = a.poll_media.text.clone();
        if let Some(counts) = counts {
            let count = counts.iter().find(|c| c.id == id).map_or(0, |c| c.count);
            label.push_str(&format!("  ·  {count}"));
        }
        let mut choice = Checkbox::new(selected.contains(&id)).label(label).disabled(ended || st.social.voting.contains(&message));
        if !poll.allow_multiselect { choice = choice.round(); }
        let answers = poll.toggle(id);
        card = card.child(choice.on_toggle(move |s: &mut S| {
            let sh = acc(s);
            if sh.social.voting.insert(message) {
                sh.intents.push(Intent::Vote { channel, message, answers: answers.clone() });
            }
        }).el(p).key(format!("answer-{id}")));
    }
    let date = expiry.map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M %Z").to_string()).unwrap_or_default();
    let status = if ended { t("Poll ended") } else if counts.is_none() { t("Results hidden") } else { t("Voting open") };
    card.child(desc(format!("{status} · {date}"), p).help(date))
}
