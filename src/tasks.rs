//! Tasks over CalDAV (ADR 8): servers such as Stalwart keep tasks as VTODOs in their
//! calendars but serve no JMAP for Tasks. Same origin, same credentials as the JMAP account.

use std::hash::{BuildHasher, Hasher};

use occur::jiff::Timestamp;

use crate::dockpost::provider::http;
use crate::exports::dockpost::provider::tasks_store::{
    self, Account, Changes, Details, Error, Task, TaskList,
};

/// Redirects followed to the calendar home, all on the account's origin.
const MAX_REDIRECTS: usize = 5;

impl tasks_store::Guest for crate::Jmap {
    // ponytail: every sync fetches every task; sync-collection with the sync-token when lists grow large.
    fn sync(account: Account, _state: Option<String>) -> Result<Changes, Error> {
        let mut lists = Vec::new();
        let mut tasks = Vec::new();
        for (index, (href, name)) in task_lists(&account)?.into_iter().enumerate() {
            let url = absolute(&account, &href)?;
            let body = expect(
                dav(
                    http::Method::Other("REPORT".into()),
                    &url,
                    Some("1"),
                    Some(QUERY),
                )?,
                207,
            )?;
            for (task, data) in responses(&body)? {
                let Some(data) = data else { continue };
                if let Some(todo) = Todo::parse(&data) {
                    tasks.push(todo.into_task(task, href.clone()));
                }
            }
            lists.push(TaskList {
                id: href,
                name,
                is_default: index == 0,
            });
        }
        Ok(Changes {
            lists,
            tasks_reset: true,
            tasks,
            removed_tasks: Vec::new(),
            state: None,
            more: false,
        })
    }

    fn create(account: Account, task: Details) -> Result<String, Error> {
        let uid = format!("{:016x}{:016x}@dockpost", random(), random());
        let href = format!(
            "{}{uid}.ics",
            task.list_id.trim_end_matches('/').to_owned() + "/"
        );
        let now = stamp();
        let mut lines = vec![
            format!("UID:{uid}"),
            format!("DTSTAMP:{now}"),
            format!("CREATED:{now}"),
        ];
        lines.extend(properties(&task, &now));
        let calendar = calendar(&lines);
        let reply = put(&account, &href, calendar, ("if-none-match", "*".to_owned()))?;
        expect(reply, 201).map(|_| href)
    }

    fn update(
        account: Account,
        _list: String,
        task: String,
        details: Details,
    ) -> Result<(), Error> {
        let url = absolute(&account, &task)?;
        let current = dav(http::Method::Get, &url, None, None)?;
        let etag = header(&current, "etag");
        let text = expect(current, 200)?;
        let updated = rewrite(&text, &details, &stamp())
            .ok_or_else(|| Error::Failed(format!("{task} holds no task")))?;
        let reply = match etag {
            Some(etag) => put(&account, &task, updated, ("if-match", etag))?,
            None => put(&account, &task, updated, ("if-match", "*".to_owned()))?,
        };
        match reply.status {
            200 | 201 | 204 => Ok(()),
            412 => Err(Error::Failed(
                "the task changed on another device; sync and try again".into(),
            )),
            _ => expect(reply, 204).map(|_| ()),
        }
    }

    fn remove(account: Account, _list: String, task: String) -> Result<(), Error> {
        let reply = dav(
            http::Method::Delete,
            &absolute(&account, &task)?,
            None,
            None,
        )?;
        match reply.status {
            200 | 204 | 404 => Ok(()),
            _ => expect(reply, 204).map(|_| ()),
        }
    }
}

/// Whether the account's server keeps tasks over CalDAV: the sign-in offers `tasks.store` then.
pub(crate) fn served(server: &str) -> bool {
    let account = Account {
        remote_id: String::new(),
        server: server.to_owned(),
    };
    task_lists(&account).is_ok_and(|lists| !lists.is_empty())
}

const HOME: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:current-user-principal/><c:calendar-home-set/></d:prop></d:propfind>"#;

const LISTS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:displayname/><d:resourcetype/><c:supported-calendar-component-set/></d:prop></d:propfind>"#;

const QUERY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VTODO"/></c:comp-filter></c:filter></c:calendar-query>"#;

const DAV: &str = "DAV:";
const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";

/// The account's calendars that keep tasks, as (href, name).
fn task_lists(account: &Account) -> Result<Vec<(String, String)>, Error> {
    collections(account, "VTODO")
}

/// The account's calendars that keep this component, as (href, name).
pub(crate) fn collections(
    account: &Account,
    component: &str,
) -> Result<Vec<(String, String)>, Error> {
    let home = home(account)?;
    let body = expect(
        dav(
            propfind(),
            &absolute(account, &home)?,
            Some("1"),
            Some(LISTS),
        )?,
        207,
    )?;
    let document = roxmltree::Document::parse(&body).map_err(crate::failed)?;
    let mut lists = Vec::new();
    for response in document
        .descendants()
        .filter(|n| n.has_tag_name((DAV, "response")))
    {
        let Some(href) = child_text(response, (DAV, "href")) else {
            continue;
        };
        let is_calendar = response
            .descendants()
            .any(|n| n.has_tag_name((CALDAV, "calendar")));
        let components: Vec<_> = response
            .descendants()
            .filter(|n| n.has_tag_name((CALDAV, "comp")))
            .filter_map(|n| n.attribute("name"))
            .collect();
        // Without the property, a calendar takes every component.
        if is_calendar && (components.is_empty() || components.contains(&component)) {
            let name = response
                .descendants()
                .find(|n| n.has_tag_name((DAV, "displayname")))
                .and_then(|n| n.text())
                .filter(|name| !name.is_empty())
                .map_or_else(|| href.clone(), str::to_owned);
            lists.push((href, name));
        }
    }
    Ok(lists)
}

/// The calendar home: from `/.well-known/caldav`, through the principal if need be.
fn home(account: &Account) -> Result<String, Error> {
    let mut url = absolute(account, "/.well-known/caldav")?;
    for _ in 0..=MAX_REDIRECTS {
        let reply = dav(propfind(), &url, Some("0"), Some(HOME))?;
        if matches!(reply.status, 301 | 302 | 303 | 307 | 308) {
            let next = header(&reply, "location")
                .ok_or_else(|| Error::Failed("a redirect without a target".into()))?;
            url = absolute(account, &next)?;
            continue;
        }
        let body = expect(reply, 207)?;
        let document = roxmltree::Document::parse(&body).map_err(crate::failed)?;
        let href = |property: (&str, &str)| {
            let node = document.descendants().find(|n| n.has_tag_name(property))?;
            child_text(node, (DAV, "href"))
        };
        if let Some(home) = href((CALDAV, "calendar-home-set")) {
            return Ok(home);
        }
        match href((DAV, "current-user-principal")) {
            Some(principal) if absolute(account, &principal)? != url => {
                url = absolute(account, &principal)?
            }
            _ => return Err(Error::Failed("the server names no calendar home".into())),
        }
    }
    Err(Error::Failed("the server redirected too many times".into()))
}

/// Each response of a multistatus: its href, and its calendar data if it has some.
pub(crate) fn responses(body: &str) -> Result<Vec<(String, Option<String>)>, Error> {
    let document = roxmltree::Document::parse(body).map_err(crate::failed)?;
    Ok(document
        .descendants()
        .filter(|n| n.has_tag_name((DAV, "response")))
        .filter_map(|response| {
            let href = child_text(response, (DAV, "href"))?;
            let data = response
                .descendants()
                .find(|n| n.has_tag_name((CALDAV, "calendar-data")))
                .and_then(|n| n.text())
                .map(str::to_owned);
            Some((href, data))
        })
        .collect())
}

fn child_text(node: roxmltree::Node, name: (&str, &str)) -> Option<String> {
    node.children()
        .find(|n| n.has_tag_name(name))
        .and_then(|n| n.text())
        .map(|text| text.trim().to_owned())
}

fn propfind() -> http::Method {
    http::Method::Other("PROPFIND".into())
}

/// A path on the account's origin, or a URL there, as an absolute URL.
pub(crate) fn absolute(account: &Account, href: &str) -> Result<String, Error> {
    let base = url::Url::parse(&account.server).map_err(crate::failed)?;
    let url = base.join(href).map_err(crate::failed)?;
    if url.origin() != base.origin() {
        return Err(Error::Failed(format!("the server points elsewhere: {url}")));
    }
    Ok(url.into())
}

pub(crate) fn dav(
    method: http::Method,
    url: &str,
    depth: Option<&str>,
    xml: Option<&str>,
) -> Result<http::Response, Error> {
    let mut headers = Vec::new();
    if let Some(depth) = depth {
        headers.push(("depth".to_owned(), depth.to_owned()));
    }
    if xml.is_some() {
        headers.push((
            "content-type".to_owned(),
            "application/xml; charset=utf-8".to_owned(),
        ));
    }
    send(http::Request {
        method,
        url: url.to_owned(),
        headers,
        body: xml.map(str::to_owned),
    })
}

pub(crate) fn put(
    account: &Account,
    href: &str,
    calendar: String,
    condition: (&str, String),
) -> Result<http::Response, Error> {
    send(http::Request {
        method: http::Method::Put,
        url: absolute(account, href)?,
        headers: vec![
            (
                "content-type".to_owned(),
                "text/calendar; charset=utf-8".to_owned(),
            ),
            (condition.0.to_owned(), condition.1),
        ],
        body: Some(calendar),
    })
}

pub(crate) fn send(request: http::Request) -> Result<http::Response, Error> {
    let reply = crate::patiently(&request).map_err(|error| match error {
        http::Error::NotPermitted(url) => Error::NotPermitted(url),
        http::Error::Failed(reason) => Error::Unreachable(reason),
    })?;
    match reply.status {
        401 | 403 => Err(Error::Unauthorized),
        429 | 500.. => Err(Error::Unreachable(format!(
            "the server answered HTTP {}",
            reply.status
        ))),
        _ => Ok(reply),
    }
}

/// The body of a reply with the `wanted` status, or of any other 2xx.
pub(crate) fn expect(reply: http::Response, wanted: u16) -> Result<String, Error> {
    if reply.status == wanted || (200..300).contains(&reply.status) {
        Ok(reply.body)
    } else {
        Err(Error::Failed(format!(
            "the server answered HTTP {}",
            reply.status
        )))
    }
}

pub(crate) fn header(reply: &http::Response, name: &str) -> Option<String> {
    reply
        .headers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, value)| value.clone())
}

/// A random number from WASI's random source, which seeds `RandomState`.
pub(crate) fn random() -> u64 {
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

fn stamp() -> String {
    Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// What a task's VTODO says, as far as the tasks contract cares.
#[derive(Debug, Default, PartialEq)]
struct Todo {
    summary: String,
    description: String,
    due: Option<String>,
    done: bool,
    important: bool,
}

impl Todo {
    /// The first VTODO in a calendar object.
    fn parse(calendar: &str) -> Option<Self> {
        let lines = unfold(calendar);
        let start = lines
            .iter()
            .position(|l| l.eq_ignore_ascii_case("BEGIN:VTODO"))?;
        let mut todo = Self::default();
        let mut depth = 0;
        for line in &lines[start + 1..] {
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("BEGIN:") {
                depth += 1;
            } else if upper.starts_with("END:") {
                if depth == 0 {
                    return Some(todo);
                }
                depth -= 1;
            } else if depth == 0 {
                let (name, value) = property(line);
                match name.as_str() {
                    "SUMMARY" => todo.summary = unescape(value),
                    "DESCRIPTION" => todo.description = unescape(value),
                    "DUE" => todo.due = day(value),
                    "STATUS" => todo.done |= value.eq_ignore_ascii_case("COMPLETED"),
                    "COMPLETED" => todo.done = true,
                    "PRIORITY" => todo.important = matches!(value.trim().parse::<u8>(), Ok(1..=4)),
                    _ => {}
                }
            }
        }
        None
    }

    fn into_task(self, id: String, list_id: String) -> Task {
        Task {
            id,
            list_id,
            title: self.summary,
            notes: self.description,
            due: self.due,
            done: self.done,
            important: self.important,
        }
    }
}

/// The VTODO lines Dockpost writes; `rewrite` replaces exactly these.
const WRITTEN: [&str; 9] = [
    "SUMMARY",
    "DESCRIPTION",
    "DUE",
    "STATUS",
    "COMPLETED",
    "PERCENT-COMPLETE",
    "PRIORITY",
    "DTSTAMP",
    "LAST-MODIFIED",
];

fn properties(task: &Details, now: &str) -> Vec<String> {
    let mut lines = vec![format!("SUMMARY:{}", escape(&task.title))];
    if !task.notes.is_empty() {
        lines.push(format!("DESCRIPTION:{}", escape(&task.notes)));
    }
    if let Some(due) = &task.due {
        lines.push(format!("DUE;VALUE=DATE:{}", due.replace('-', "")));
    }
    if task.done {
        lines.extend([
            "STATUS:COMPLETED".to_owned(),
            format!("COMPLETED:{now}"),
            "PERCENT-COMPLETE:100".to_owned(),
        ]);
    } else {
        lines.push("STATUS:NEEDS-ACTION".to_owned());
    }
    if task.important {
        lines.push("PRIORITY:1".to_owned());
    }
    lines.push(format!("LAST-MODIFIED:{now}"));
    lines
}

/// The calendar object with its VTODO's properties set to `task`, everything else kept.
fn rewrite(calendar: &str, task: &Details, now: &str) -> Option<String> {
    let lines = unfold(calendar);
    let start = lines
        .iter()
        .position(|l| l.eq_ignore_ascii_case("BEGIN:VTODO"))?;
    let mut out: Vec<String> = lines[..=start].to_vec();
    let mut depth = 0;
    let mut kept_priority = None;
    let mut rest = lines[start + 1..].iter();
    for line in rest.by_ref() {
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("BEGIN:") {
            depth += 1;
        } else if upper.starts_with("END:") && depth == 0 {
            break;
        } else if upper.starts_with("END:") {
            depth -= 1;
        } else if depth == 0 {
            let (name, value) = property(line);
            // A low priority stays when the task is not important; only an important one is lowered.
            if name == "PRIORITY"
                && !task.important
                && !matches!(value.trim().parse::<u8>(), Ok(1..=4))
            {
                kept_priority = Some(line.clone());
            }
            if WRITTEN.contains(&name.as_str()) {
                continue;
            }
        }
        out.push(line.clone());
    }
    out.extend(properties(task, now));
    out.extend(kept_priority);
    out.push(format!("DTSTAMP:{now}"));
    out.push("END:VTODO".to_owned());
    out.extend(rest.cloned());
    Some(fold(&out))
}

fn calendar(todo: &[String]) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//Dockpost//Dockpost//EN".to_owned(),
        "BEGIN:VTODO".to_owned(),
    ];
    lines.extend_from_slice(todo);
    lines.extend(["END:VTODO".to_owned(), "END:VCALENDAR".to_owned()]);
    fold(&lines)
}

/// The content lines of an iCalendar text, continuation lines joined.
pub(crate) fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(continued), Some(last)) => last.push_str(continued),
            _ if line.is_empty() => {}
            _ => lines.push(line.to_owned()),
        }
    }
    lines
}

/// Content lines as iCalendar text, each folded at 75 octets.
fn fold(lines: &[String]) -> String {
    let mut text = String::new();
    for line in lines {
        let mut width = 0;
        for c in line.chars() {
            if width + c.len_utf8() > 75 {
                text.push_str("\r\n ");
                width = 1;
            }
            text.push(c);
            width += c.len_utf8();
        }
        text.push_str("\r\n");
    }
    text
}

/// A content line's name, upper-cased, and its value; parameters are dropped.
pub(crate) fn property(line: &str) -> (String, &str) {
    let Some(colon) = value_start(line) else {
        return (String::new(), "");
    };
    let name = line[..colon].split(';').next().unwrap_or_default();
    (name.to_ascii_uppercase(), &line[colon + 1..])
}

/// Where the value starts: the first colon outside a quoted parameter.
fn value_start(line: &str) -> Option<usize> {
    let mut quoted = false;
    line.char_indices().find_map(|(i, c)| match c {
        '"' => {
            quoted = !quoted;
            None
        }
        ':' if !quoted => Some(i),
        _ => None,
    })
}

/// The day of a DATE or DATE-TIME value, such as `20261224T170000Z`, as `2026-12-24`.
// ponytail: a UTC or zoned time keeps the day it names, not the day in the user's zone.
fn day(value: &str) -> Option<String> {
    let digits = value.trim().get(..8)?;
    digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| format!("{}-{}-{}", &digits[..4], &digits[4..6], &digits[6..]))
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace('\n', "\\n")
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STALWART: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Example//EN\r\nBEGIN:VTODO\r\nUID:1@example.com\r\nDTSTAMP:20261201T080000Z\r\nSUMMARY:Pay the rent\\, today\r\nDESCRIPTION:First line\\nsecond li\r\n ne\r\nDUE;TZID=Europe/Berlin:20261224T170000\r\nPRIORITY:1\r\nX-CUSTOM:kept\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:Reminder\r\nEND:VALARM\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";

    fn details(done: bool, important: bool) -> Details {
        Details {
            list_id: "/dav/cal/jane/default/".into(),
            title: "Pay the rent, now".into(),
            notes: String::new(),
            due: Some("2026-12-31".into()),
            done,
            important,
            time_zone: None,
        }
    }

    #[test]
    fn reads_a_vtodo_with_folded_escaped_and_zoned_values() {
        let todo = Todo::parse(STALWART).unwrap();

        assert_eq!(
            todo,
            Todo {
                summary: "Pay the rent, today".into(),
                description: "First line\nsecond line".into(),
                due: Some("2026-12-24".into()),
                done: false,
                important: true,
            }
        );
        assert!(
            Todo::parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
                .is_none()
        );
        let done = STALWART.replace("PRIORITY:1", "STATUS:COMPLETED\r\nPRIORITY:9");
        assert_eq!(
            Todo::parse(&done).map(|t| (t.done, t.important)),
            Some((true, false))
        );
    }

    #[test]
    fn rewriting_sets_the_task_and_keeps_what_dockpost_does_not_know() {
        let text = rewrite(STALWART, &details(true, false), "20261210T120000Z").unwrap();
        let todo = Todo::parse(&text).unwrap();

        assert_eq!(todo.summary, "Pay the rent, now");
        assert_eq!(todo.description, "");
        assert_eq!(todo.due.as_deref(), Some("2026-12-31"));
        assert!(todo.done && !todo.important);
        for kept in [
            "UID:1@example.com",
            "X-CUSTOM:kept",
            "ACTION:DISPLAY",
            "DESCRIPTION:Reminder",
            "END:VCALENDAR",
        ] {
            assert!(text.contains(kept), "{kept} lost in {text}");
        }
        assert_eq!(text.matches("DTSTAMP").count(), 1);
        assert!(!text.contains("DTSTAMP:20261201T080000Z"));
    }

    #[test]
    fn a_created_task_reads_back_as_written() {
        let mut lines = vec!["UID:2@dockpost".to_owned()];
        let mut task = details(false, true);
        task.notes = "A long note; with commas, and a backslash \\ that goes well past the seventy-five octets of one line".into();
        lines.extend(properties(&task, "20261210T120000Z"));

        let text = calendar(&lines);

        assert!(text.lines().all(|l| l.len() <= 76), "{text}");
        let todo = Todo::parse(&text).unwrap();
        assert_eq!(
            (todo.description.as_str(), todo.important, todo.done),
            (task.notes.as_str(), true, false)
        );
    }

    #[test]
    fn finds_hrefs_and_calendar_data_in_a_multistatus() {
        let body = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:" xmlns:A="urn:ietf:params:xml:ns:caldav"><D:response><D:href>/dav/cal/jane/default/1.ics</D:href><D:propstat><D:prop><A:calendar-data>BEGIN:VCALENDAR&#13;
END:VCALENDAR</A:calendar-data></D:prop></D:propstat></D:response><D:response><D:href>/dav/cal/jane/default/</D:href></D:response></D:multistatus>"#;

        let found = responses(body).unwrap();

        assert_eq!(found[0].0, "/dav/cal/jane/default/1.ics");
        assert!(
            found[0]
                .1
                .as_deref()
                .unwrap()
                .starts_with("BEGIN:VCALENDAR")
        );
        assert_eq!(found[1], ("/dav/cal/jane/default/".into(), None));
    }
}
