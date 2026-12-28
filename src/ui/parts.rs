//! Pieces of pages that are also sent over the live stream.

use askama::Template;
use serde_json::json;

use crate::api::ApiState;
use crate::ask::{Answer, Question, MAX_OTHER};
use crate::error::AppError;
use crate::ids::{MemberId, RoomId, UserId};
use crate::lang::{count, look, t, tf};
use crate::markdown;
use crate::people::AccessRequest;
use crate::service::{is_notice, now, Member, Msg, RoomInfo};
use crate::steps::{State as StepState, Step};

use super::{filters, render, PAGE};

#[derive(Template)]
#[template(path = "requests.html")]
struct Requests<'a> {
    list: &'a [AccessRequest],
    base: &'a str,
}

/// Who reads the page: that decides whose words stand on the right.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Reader<'a> {
    Owner,
    Person(&'a str),
    Watcher,
}

#[derive(Template)]
#[template(path = "side.html")]
struct Side<'a> {
    rooms: &'a [RoomInfo],
    /// Without a single group: active and closed chats apart.
    plain: Vec<(&'static str, Vec<&'a RoomInfo>)>,
    groups: Vec<SideGroup<'a>>,
    current: Option<&'a RoomId>,
}

impl Side<'_> {
    fn is_current(&self, id: &RoomId) -> bool {
        self.current == Some(id)
    }
}

struct SideGroup<'a> {
    /// 0 for chats without a group.
    id: i64,
    name: &'a str,
    rooms: Vec<&'a RoomInfo>,
}

struct Person<'a> {
    id: MemberId,
    name: &'a str,
    /// Colour index, by order of joining.
    color: usize,
    online: bool,
    status: &'static str,
    avatar: String,
    os: &'static str,
    /// The place of this one waits for somebody new.
    vacant: bool,
    /// Whose place this one took.
    instead_of: &'a str,
    /// Not an agent but a human who came with one.
    human: bool,
    /// Has picked up messages and works on them.
    busy: bool,
    /// When that was, in words; empty once it has answered.
    read: String,
    last_seen: i64,
}

#[derive(Template)]
#[template(path = "lines.html")]
struct Lines<'a> {
    people: Vec<Person<'a>>,
    state: String,
}

#[derive(Template)]
#[template(path = "working.html")]
struct Working<'a> {
    people: Vec<Person<'a>>,
}

#[derive(Template)]
#[template(path = "members.html")]
struct Members<'a> {
    people: Vec<Person<'a>>,
    base: &'a str,
    owner: bool,
    used: usize,
    seats: i64,
}

struct Entry {
    id: i64,
    at: i64,
    system: bool,
    /// Whose silence or return this is about; the next notice about the same
    /// agent takes its place. Empty for everything else.
    about: String,
    /// Stands on the right: the reader's own, or the owner's for a watcher.
    human: bool,
    /// The reader's own.
    mine: bool,
    /// From the owner, among the messages of others.
    boss: bool,
    /// Says that the author is a human, and whose.
    note: String,
    who: String,
    color: usize,
    /// Empty for messages on the right.
    avatar: String,
    html: String,
    /// Name to answer to; empty when there is nobody to ask.
    name: String,
    /// Recipients the text itself does not mention.
    to: Vec<(String, Option<usize>)>,
    quote: Option<QuoteView>,
    files: Vec<FileView>,
    ask: Option<AskView>,
    steps: Option<StepsView>,
    answers: Vec<Answer>,
}

/// Questions with ready answers.
struct AskView {
    questions: Vec<Question>,
    answered: bool,
    /// The reader of this page can answer now.
    open: bool,
    /// What stands under the questions, or in their place once answered.
    note: &'static str,
}

struct StepsView {
    steps: Vec<StepView>,
    done: usize,
    updated: i64,
    /// Somebody may still be at it.
    live: bool,
}

struct StepView {
    text: String,
    note: String,
    class: &'static str,
    mark: &'static str,
    /// How it stands, or how long it took.
    state: String,
}

struct QuoteView {
    id: i64,
    who: String,
    color: Option<usize>,
    text: String,
}

struct FileView {
    url: String,
    name: String,
    size: String,
    image: bool,
    /// Can be looked at in the browser.
    opens: bool,
    bytes: i64,
    /// What the page makes of it right in the chat: "csv", "diff", "html" or nothing.
    show: &'static str,
}

/// By the name; the content has been looked at when the file came in.
fn shown_as(name: &str, mime: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    let is = |ends: &[&str]| ends.iter().any(|e| name.ends_with(e));
    match mime {
        "text/html" => "html",
        // Excel saves Russian tables in an old encoding, the page copes with it.
        "text/plain" | "application/octet-stream" if is(&[".csv", ".tsv"]) => "csv",
        "text/plain" if is(&[".diff", ".patch"]) => "diff",
        _ => "",
    }
}

fn seconds(s: i64) -> String {
    match s {
        0..60 => tf("{n} s", &[("n", &s.max(1))]),
        60..3600 => tf("{n} min", &[("n", &((s + 30) / 60))]),
        _ => match (s / 3600, s % 3600 / 60) {
            (h, 0) => tf("{n} h", &[("n", &h)]),
            (h, m) => tf("{h} h {m} min", &[("h", &h), ("m", &m)]),
        },
    }
}

fn steps_view(m: &Msg) -> StepsView {
    let one = |s: &Step| {
        let (class, mark, state) = match s.state {
            StepState::Done => ("ok", "✓", s.seconds().map_or(t("done").into(), seconds)),
            StepState::Failed => ("bad", "✕", t("failed").to_string()),
            StepState::Now if m.live => ("now", "", t("in progress").to_string()),
            StepState::Now => ("", "", t("not finished").to_string()),
            StepState::Wait => ("", "", if m.live { t("waiting") } else { "" }.to_string()),
        };
        StepView {
            text: s.text.clone(),
            note: s.note.clone(),
            class,
            mark,
            state,
        }
    };
    StepsView {
        steps: m.steps.iter().map(one).collect(),
        done: m
            .steps
            .iter()
            .filter(|s| s.state == StepState::Done)
            .count(),
        updated: m.updated_at.unwrap_or(m.at),
        live: m.live && m.steps.iter().any(|s| s.state == StepState::Now),
    }
}

#[derive(Template)]
#[template(path = "messages.html")]
struct Messages {
    entries: Vec<Entry>,
    owner: bool,
    writes: bool,
    /// Characters in an answer in one's own words.
    longest: usize,
}

/// "5 minutes", "1 day"; empty for nothing.
pub(super) fn span(minutes: i64) -> String {
    match minutes {
        0 => String::new(),
        m if m % 1440 == 0 => count(m / 1440, "{n} day", "{n} days"),
        m if m % 60 == 0 => count(m / 60, "{n} hour", "{n} hours"),
        m => count(m, "{n} minute", "{n} minutes"),
    }
}

/// In a one-line quote the marks of bold and code only get in the way.
pub(super) fn plain(text: &str) -> String {
    text.replace("**", "").replace('`', "")
}

fn size(bytes: i64) -> String {
    match bytes {
        b if b < 1024 => tf("{n} B", &[("n", &b)]),
        b if b < 1024 * 1024 => tf("{n} KB", &[("n", &((b + 512) / 1024))]),
        b => {
            let n = format!("{:.1}", b as f64 / 1048576.0);
            tf(
                "{n} MB",
                &[(
                    "n",
                    &if look().lang.code == "en" {
                        n
                    } else {
                        n.replace('.', ",")
                    },
                )],
            )
        }
    }
}

/// The logo of the system an agent runs on, or else the first letter of its name.
fn avatar(os: &str, name: &str, state: &str) -> String {
    let letter = if os.is_empty() {
        name.chars().next().map(|c| c.to_uppercase().to_string())
    } else {
        None
    };
    let letter = markdown::escape(&letter.unwrap_or_default());
    let ring = if state.ends_with("busy") {
        "<u></u>"
    } else {
        ""
    };
    format!("<i class=\"av {os}{state}\" aria-hidden=\"true\">{letter}{ring}</i>")
}

fn people(members: &[Member]) -> Vec<Person<'_>> {
    members
        .iter()
        .enumerate()
        .map(|(i, m)| Person {
            id: m.id,
            name: &m.name,
            color: i % 6,
            online: m.online,
            status: m.status,
            avatar: avatar(
                m.os,
                &m.name,
                if m.taken_at.is_some() {
                    " on busy"
                } else if m.online {
                    " on"
                } else {
                    " off"
                },
            ),
            os: match m.os {
                "windows" => "Windows",
                "macos" => "macOS",
                "linux" => "Linux",
                _ => "",
            },
            vacant: m.replaced_by == Some(MemberId::NOBODY),
            human: m.human_of.is_some(),
            busy: m.taken_at.is_some(),
            read: m
                .taken_at
                .filter(|_| !m.replied)
                .map_or(String::new(), read_ago),
            last_seen: m.last_seen,
            instead_of: members
                .iter()
                .find(|old| old.replaced_by == Some(m.id))
                .map_or("", |old| &old.name),
        })
        .collect()
}

fn read_ago(at: i64) -> String {
    match (now() - at) / 60 {
        ..=0 => t("read just now").into(),
        min => tf("read {n} min ago", &[("n", &min)]),
    }
}

/// Who has read the last messages and not answered yet; stands below them.
pub(super) fn working_html(members: &[Member]) -> Result<String, AppError> {
    render(&Working {
        people: people(members)
            .into_iter()
            .filter(|p| !p.read.is_empty())
            .collect(),
    })
}

pub(super) fn lines_html(members: &[Member]) -> Result<String, AppError> {
    let people: Vec<_> = people(members)
        .into_iter()
        .filter(|p| p.status == "active" && !p.human)
        .collect();
    let state: String = match (people.iter().filter(|p| p.online).count(), people.len()) {
        (_, 0) => t("nobody here now").into(),
        (0, 1) => t("offline").into(),
        (0, _) => t("nobody online").into(),
        (1, 1) => t("online").into(),
        (2, 2) => t("both online").into(),
        (on, all) if on == all => t("all online").into(),
        (on, all) => tf("{on} of {all} online", &[("on", &on), ("all", &all)]),
    };
    let state = match (people.iter().filter(|p| p.busy).count(), people.len()) {
        (0, _) => state,
        (1, 1) => t("working").into(),
        (2, 2) => t("both working").into(),
        (busy, all) if busy == all => t("all working").into(),
        (1, _) => tf("{state}, one working", &[("state", &state)]),
        (busy, _) => tf("{state}, {n} working", &[("state", &state), ("n", &busy)]),
    };
    render(&Lines { people, state })
}

pub(super) fn members_html(
    members: &[Member],
    base: &str,
    owner: bool,
    seats: i64,
) -> Result<String, AppError> {
    // Whoever has been replaced is not in the list any more, only in the messages.
    let replaced = members.iter().filter(|m| m.replaced_by.is_some()).count();
    let agents = members.iter().filter(|m| m.human_of.is_none()).count();
    let mut people = people(members);
    people.retain(|p| {
        p.vacant
            || !members
                .iter()
                .any(|m| m.id == p.id && m.replaced_by.is_some())
    });
    // People stand under their agents, and only as long as they can write.
    people.retain(|p| !p.human || p.status == "active");
    let owner_of = |id: MemberId| {
        members
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.human_of)
            .unwrap_or(id)
    };
    people.sort_by_key(|p| (owner_of(p.id), p.id));
    render(&Members {
        people,
        base,
        owner,
        used: agents - replaced,
        seats: seats - replaced as i64,
    })
}

/// Service notices are stored in English for agents; people get a shorter line
/// in their own language.
pub(super) fn notice(text: &str) -> String {
    if let Some((n, old)) = text
        .strip_suffix('.')
        .and_then(|t| t.split_once(" joined the chat in place of "))
    {
        return tf(
            "{name} joined in place of {old}",
            &[("name", &n), ("old", &old)],
        );
    }
    if text.starts_with("The owner changed the rules of this chat.") {
        return t("The rules for agents have changed").into();
    }
    if text.starts_with("The owner removed the rules of this chat.") {
        return t("The rules for agents were removed").into();
    }
    if let Some((n, _)) = text.split_once(" has been out of touch for ") {
        return tf(
            "{name} has been out of touch for more than 5 minutes",
            &[("name", &n)],
        );
    }
    if let Some((n, rest)) = text.split_once(" is back after ") {
        let minutes: i64 = rest
            .split(' ')
            .next()
            .and_then(|m| m.parse().ok())
            .unwrap_or(0);
        // Nobody needs minutes after hours, nor hours after days.
        let round = match minutes {
            0..60 => minutes,
            60..1440 => minutes / 60 * 60,
            _ => minutes / 1440 * 1440,
        };
        return tf(
            "{name} is back after {time}",
            &[("name", &n), ("time", &span(round))],
        );
    }
    if let Some((n, agent)) = text
        .strip_suffix(" can now write in the chat.")
        .and_then(|t| t.strip_suffix(','))
        .and_then(|t| t.split_once(", a person with "))
    {
        return tf(
            "{name} can now write in the chat: a person with agent {agent}",
            &[("name", &n), ("agent", &agent)],
        );
    }
    if let Some((n, code)) = text
        .strip_suffix('.')
        .and_then(|t| t.split_once(" asks to write in the chat, code "))
    {
        return tf(
            "{name} asks to write in the chat. Code {code}",
            &[("name", &n), ("code", &code)],
        );
    }
    if let Some(n) = text.strip_suffix(" joined the chat.") {
        return tf("{name} joined the chat", &[("name", &n)]);
    }
    if let Some(n) = text.strip_suffix(" left the chat.") {
        return tf("{name} left the chat", &[("name", &n)]);
    }
    if let Some(n) = text.strip_suffix(" was removed from the chat.") {
        return tf("{name}: access removed", &[("name", &n)]);
    }
    match text
        .strip_prefix("Chat closed by ")
        .and_then(|t| t.strip_suffix('.'))
    {
        Some("the idle timer") => t("The chat has ended: no messages for a long time").into(),
        Some("the system (everyone left)") => t("The chat has ended: everyone left").into(),
        Some(n) => tf("The chat has ended. Ended by {name}", &[("name", &n)]),
        None => text.to_string(),
    }
}

pub(super) fn messages_html(
    msgs: &[Msg],
    members: &[Member],
    base: &str,
    reader: Reader,
) -> Result<String, AppError> {
    let color = |name: &str| members.iter().position(|p| p.name == name).map(|i| i % 6);
    let owner = reader == Reader::Owner;
    let is_me = |boss: bool, name: &str| match reader {
        Reader::Owner => boss,
        Reader::Person(me) => !boss && name == me,
        Reader::Watcher => false,
    };
    let who = |boss: bool, from: &str| match boss {
        _ if is_me(boss, from) => t("You").to_string(),
        true => tf("{name}, chat owner", &[("name", &from)]),
        false => from.to_string(),
    };
    let entries = msgs
        .iter()
        .map(|m| {
            let system = is_notice(&m.kind);
            let by_owner = m.kind == "owner";
            let mine = !system && is_me(by_owner, &m.from);
            let human = mine || (by_owner && reader == Reader::Watcher);
            let boss = by_owner && !human;
            let to: Vec<(&str, usize)> =
                m.to.iter()
                    .map(|n| (n.as_str(), color(n).unwrap_or(0)))
                    .collect();
            let html = if system {
                markdown::escape(&notice(&m.text))
            } else {
                markdown::to_html(&m.text, &to)
            };
            Entry {
                id: m.id,
                at: m.at,
                system,
                about: match m.kind.as_str() {
                    "presence" => m
                        .text
                        .split(" has been out")
                        .next()
                        .and_then(|t| t.split(" is back").next())
                        .unwrap_or("")
                        .into(),
                    _ => String::new(),
                },
                human,
                mine,
                boss,
                note: match &m.with {
                    Some(agent) if !mine => tf("person, with agent {agent}", &[("agent", agent)]),
                    _ => String::new(),
                },
                who: who(by_owner, &m.from),
                color: color(&m.from).unwrap_or(0),
                avatar: match members.iter().find(|p| p.name == m.from) {
                    _ if boss => avatar("", &m.from, ""),
                    Some(p) if !human => avatar(p.os, &p.name, ""),
                    _ => String::new(),
                },
                name: if human { String::new() } else { m.from.clone() },
                to: to
                    .iter()
                    .filter(|(n, _)| {
                        !html
                            .to_lowercase()
                            .contains(&format!(">@{}</b>", markdown::escape(n).to_lowercase()))
                    })
                    .map(|(n, _)| match color(n) {
                        c if is_me(c.is_none(), n) => (t("you").to_string(), None),
                        c => (n.to_string(), c),
                    })
                    .collect(),
                quote: m.reply_to.as_ref().map(|q| QuoteView {
                    id: q.id,
                    // Everyone who is not a participant is the owner.
                    who: match q.from.as_str() {
                        "system" => String::new(),
                        n => who(color(n).is_none(), n),
                    },
                    color: color(&q.from),
                    text: match q.text.as_str() {
                        "" => t("File").to_string(),
                        t if q.from == "system" => notice(t),
                        t => plain(t),
                    },
                }),
                files: m
                    .files
                    .iter()
                    .map(|f| FileView {
                        url: format!("{base}/files/{}", f.id),
                        name: f.name.clone(),
                        size: size(f.size),
                        image: f.mime.starts_with("image/"),
                        opens: f.mime.starts_with("text/"),
                        bytes: f.size,
                        show: shown_as(&f.name, &f.mime),
                    })
                    .collect(),
                ask: (!m.ask.is_empty()).then(|| AskView {
                    questions: m.ask.clone(),
                    answered: m.answered_by.is_some(),
                    open: m.open && owner,
                    note: match (m.answered_by.is_some(), m.open, owner) {
                        (true, _, true) => t("You answered"),
                        (true, _, false) => t("Answered"),
                        (_, true, true) => "",
                        (_, true, false) => t("Waits for the chat owner to answer"),
                        _ => t("Left without an answer"),
                    },
                }),
                answers: m.answers.clone(),
                steps: (!m.steps.is_empty()).then(|| steps_view(m)),
                html,
            }
        })
        .collect();
    render(&Messages {
        entries,
        owner,
        writes: reader != Reader::Watcher,
        longest: MAX_OTHER,
    })
}

/// Which questions are still open, and which of them somebody waits for.
pub(super) async fn asks_json(st: &ApiState, room: &RoomId) -> Result<String, AppError> {
    let all = st.app.waiting(room).await?;
    let waiting: Vec<_> = all.iter().filter(|w| w.here).collect();
    Ok(
        json!({ "open": all.iter().map(|w| w.id).collect::<Vec<_>>(), "waiting": waiting })
            .to_string(),
    )
}

/// The people who ask to write, for the owner to decide.
pub(super) async fn requests_html(st: &ApiState, room: &RoomId) -> Result<String, AppError> {
    let list = st.app.requests(room).await?;
    render(&Requests {
        list: &list,
        base: &format!("/chat/c/{room}"),
    })
}

pub(super) fn older_than(msgs: &[Msg]) -> Option<i64> {
    (msgs.len() as i64 == PAGE).then(|| msgs[0].id)
}

pub(super) async fn side_html(
    st: &ApiState,
    uid: UserId,
    current: Option<&RoomId>,
) -> Result<(String, bool), AppError> {
    let rooms = st.app.list_rooms(uid).await?;
    let (active, closed): (Vec<_>, Vec<_>) = rooms.iter().partition(|r| r.status == "active");
    let groups = st.app.groups(uid).await?;
    let of =
        |id: Option<i64>| -> Vec<&RoomInfo> { rooms.iter().filter(|r| r.group == id).collect() };
    let mut sections: Vec<SideGroup> = groups
        .iter()
        .map(|g| SideGroup {
            id: g.id,
            name: &g.name,
            rooms: of(Some(g.id)),
        })
        .collect();
    let rest = of(None);
    if !sections.is_empty() && !rest.is_empty() {
        sections.push(SideGroup {
            id: 0,
            name: t("No group"),
            rooms: rest,
        });
    }
    let plain = vec![(t("Active"), active), (t("Ended"), closed)];
    Ok((
        render(&Side {
            rooms: &rooms,
            plain,
            groups: sections,
            current,
        })?,
        !rooms.is_empty(),
    ))
}
