//! Calendars over JMAP (draft-ietf-jmap-calendars). Servers such as Stalwart don't expand
//! recurrences, so the provider expands each series within the window itself: an occurrence's
//! ID is its series' ID and its recurrence ID, such as `c/2026-12-21T10:00:00`.

use std::collections::{BTreeSet, HashMap};

use dockpost_jmap::{GetResponse, Request, Response, Session, SetResponse};
use occur::Occurrence;
use occur::jiff::civil::{Date, DateTime};
use occur::jiff::tz::TimeZone;
use occur::jiff::{Span, Timestamp, ZonedDateTime};
use occur::options::{Compat, MultipleRrules, Options};
use occur::sets::RecurrenceSet;
use occur::spec::codec::jscal::from_jscal;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::exports::dockpost::provider::calendar_guests::{self as gst, Invited, Meeting, Synced};
use crate::exports::dockpost::provider::calendar_reminders::{self as rem, Reminders};
use crate::exports::dockpost::provider::calendar_store::{
    self as cal, Account, Changes, Details, Error, Scope,
};
use crate::{Jmap, guests, http};
use crate::{failed, refused};

const CALENDARS: &str = "urn:ietf:params:jmap:calendars";
const LOCAL: &str = "%Y-%m-%dT%H:%M:%S";

impl cal::Guest for Jmap {
    fn sync(account: Account, state: Option<String>, window: cal::Span) -> Result<Changes, Error> {
        <Jmap as rem::Guest>::sync(account, state, window).map(|synced| synced.changes)
    }

    fn create(account: Account, details: Details) -> Result<String, Error> {
        <Jmap as rem::Guest>::create(account, details, None)
    }

    fn update(
        account: Account,
        event: String,
        details: Details,
        scope: Scope,
    ) -> Result<(), Error> {
        <Jmap as rem::Guest>::update(account, event, details, None, scope)
    }

    fn remove(account: Account, event: String, scope: Scope) -> Result<(), Error> {
        let remote = Remote::connect(&account, CALENDARS)?;
        match (split(&event), scope) {
            ((id, Some(recurrence)), Scope::Occurrence) => {
                let (mut overrides, event) = match remote.overrides(id) {
                    Err(Error::Failed(reason)) if reason == NOT_FOUND => return Ok(()),
                    found => found?,
                };
                overrides.insert(recurrence.to_owned(), json!({ "excluded": true }));
                let patch = json!({ "recurrenceOverrides": overrides });
                remote.update(id, patch, guests::concerns_guests(&event))
            }
            ((id, _), _) => {
                let tells = match remote.event(id, &guests::PEOPLE) {
                    Err(Error::Failed(reason)) if reason == NOT_FOUND => return Ok(()),
                    found => guests::concerns_guests(&found?),
                };
                let mut request = remote.request();
                let call = request.call(
                    "CalendarEvent/set",
                    json!({ "accountId": remote.account, "destroy": [id],
                        "sendSchedulingMessages": tells }),
                );
                let result: SetResponse = remote.send(&request)?.get(&call).map_err(failed)?;
                match result.destroy_refused(id) {
                    Some(error) if error.kind != "notFound" => Err(refused(error.clone())),
                    _ => Ok(()),
                }
            }
        }
    }
}

impl rem::Guest for Jmap {
    fn sync(
        account: Account,
        state: Option<String>,
        window: cal::Span,
    ) -> Result<rem::Synced, Error> {
        let synced = <Jmap as gst::Guest>::sync(account, state, window)?;
        Ok(rem::Synced {
            changes: synced.changes,
            reminders: synced.reminders,
        })
    }

    fn create(
        account: Account,
        details: Details,
        reminders: Option<Vec<u32>>,
    ) -> Result<String, Error> {
        <Jmap as gst::Guest>::create(account, details, reminders, None)
    }

    fn update(
        account: Account,
        event: String,
        details: Details,
        reminders: Option<Vec<u32>>,
        scope: Scope,
    ) -> Result<(), Error> {
        <Jmap as gst::Guest>::update(account, event, details, reminders, None, scope)
    }
}

impl gst::Guest for Jmap {
    /// Checks the events' state first and fetches every event only when it moved on.
    fn sync(account: Account, state: Option<String>, window: cal::Span) -> Result<Synced, Error> {
        let remote = Remote::connect(&account, CALENDARS)?;
        let mut request = remote.request();
        let calendars = request.call("Calendar/get", json!({ "accountId": remote.account }));
        let probe = request.call(
            "CalendarEvent/get",
            json!({ "accountId": remote.account, "ids": [] }),
        );
        let response = remote.send(&request)?;
        let calendars: GetResponse<Calendar> = response.get(&calendars).map_err(failed)?;
        let probe: GetResponse<Value> = response.get(&probe).map_err(failed)?;
        let calendars = calendars.list;
        let defaults: Defaults = calendars.iter().map(Calendar::defaults).collect();
        let calendars = calendars.into_iter().map(Calendar::into_wit).collect();
        // The number goes up when more of an event is read, so that all are fetched once more.
        let key = |events: &str| format!("2/{}-{}/{events}", window.start, window.end);
        if state.as_deref() == Some(key(&probe.state).as_str()) {
            let changes = Changes {
                calendars,
                events_reset: false,
                events: Vec::new(),
                removed_events: Vec::new(),
                state,
                more: false,
            };
            return Ok(Synced {
                changes,
                reminders: Vec::new(),
                meetings: Vec::new(),
                invites: true,
            });
        }
        // ponytail: fetches every event ever stored; query by date once calendars get large.
        let mut request = remote.request();
        let get = request.call(
            "CalendarEvent/get",
            json!({ "accountId": remote.account, "ids": null }),
        );
        let events: GetResponse<Value> = remote.send(&request)?.get(&get).map_err(failed)?;
        let state = Some(key(&events.state));
        let (mut found, mut reminders, mut meetings) = (Vec::new(), Vec::new(), Vec::new());
        for (event, minutes, meeting) in
            (events.list.iter()).flat_map(|event| occurrences(event, &window, &defaults))
        {
            reminders.push(Reminders {
                event: event.id.clone(),
                minutes,
            });
            meetings.extend(meeting);
            found.push(event);
        }
        let changes = Changes {
            calendars,
            events_reset: true,
            events: found,
            removed_events: Vec::new(),
            state,
            more: false,
        };
        Ok(Synced {
            changes,
            reminders,
            meetings,
            // Whoever asks for it gets it done (`sendSchedulingMessages`).
            invites: true,
        })
    }

    fn create(
        account: Account,
        details: Details,
        reminders: Option<Vec<u32>>,
        invited: Option<Invited>,
    ) -> Result<String, Error> {
        let remote = Remote::connect(&account, CALENDARS)?;
        let mut event = fields(&details);
        if let Some(recurrence) = &details.recurrence {
            event.insert(RULE.into(), rule(recurrence));
        }
        if let Some(minutes) = &reminders {
            event.insert("alerts".into(), alerts(minutes, &Value::Null));
        }
        if let Some(invited) = &invited {
            event.extend(guests::invite(invited, &Value::Null));
        }
        let mut request = remote.request();
        let call = request.call(
            "CalendarEvent/set",
            json!({ "accountId": remote.account, "create": { "new": event },
                "sendSchedulingMessages": invited.is_some() }),
        );
        let result: SetResponse = remote.send(&request)?.get(&call).map_err(failed)?;
        result.created_id("new").map_err(refused)
    }

    /// A series keeps its rule unless `details` brings one; moving one of its occurrences
    /// moves every occurrence by as much.
    fn update(
        account: Account,
        event: String,
        details: Details,
        reminders: Option<Vec<u32>>,
        invited: Option<Invited>,
        scope: Scope,
    ) -> Result<(), Error> {
        let remote = Remote::connect(&account, CALENDARS)?;
        let (id, recurrence) = split(&event);
        let mut patch = fields(&details);
        match (recurrence, scope) {
            (Some(recurrence), Scope::Occurrence) => {
                patch.remove("calendarIds");
                let (mut overrides, event) = remote.overrides(id)?;
                let was = overrides.get(recurrence).cloned().unwrap_or_default();
                let tells = guests::concerns_guests(&event);
                let mut usual = event.clone();
                usual["start"] = json!(recurrence);
                for (key, value) in was.as_object().into_iter().flatten() {
                    usual[key] = value.clone();
                }
                if tells && other_time(&usual, &patch) {
                    let people = guests::ask_again(&event, &usual["participants"]);
                    patch.insert("participants".into(), people);
                } else if let Some(people) = was.get("participants") {
                    patch.insert("participants".into(), people.clone());
                }
                // An override takes only `alerts`, not `useDefaultAlerts`.
                let alerts = match &reminders {
                    Some(minutes) if was["alerts"].is_object() => {
                        Some(alerts(minutes, &was["alerts"]))
                    }
                    Some(minutes) => {
                        Some(alerts(minutes, &remote.event(id, &["alerts"])?["alerts"]))
                    }
                    None => was.get("alerts").cloned(),
                };
                patch.extend(alerts.map(|alerts| ("alerts".to_owned(), alerts)));
                overrides.insert(recurrence.to_owned(), Value::Object(patch));
                remote.update(id, json!({ "recurrenceOverrides": overrides }), tells)
            }
            (recurrence, _) => {
                let before = remote.event(id, &SCHEDULE)?;
                if let Some(recurrence) = recurrence {
                    let moved = local(&patch["start"]).zip(parse_local(recurrence));
                    let start =
                        local(&before["start"])
                            .zip(moved)
                            .and_then(|(base, (to, from))| {
                                base.checked_add(to.duration_since(from)).ok()
                            });
                    if let Some(start) = start {
                        patch.insert("start".into(), json!(format_local(start)));
                    }
                }
                let old = rules(&before);
                let new = details.recurrence.as_ref().map(rule);
                // Versions before 0.15 wrote only the old form, which nobody else understood.
                if let Some(rule) = new.or_else(|| old.first().cloned()) {
                    patch.insert(RULE.into(), rule);
                    if before.get(OLD_RULES).is_some() {
                        patch.insert(OLD_RULES.into(), Value::Null);
                    }
                }
                if let Some(minutes) = &reminders {
                    let event = remote.event(id, &["alerts"])?;
                    patch.insert("alerts".into(), alerts(minutes, &event["alerts"]));
                    patch.insert("useDefaultAlerts".into(), json!(false));
                }
                let mut tells = guests::concerns_guests(&before);
                let mut people = before["participants"].clone();
                if let Some(invited) = &invited {
                    let new = guests::invite(invited, &people);
                    people = new["participants"].clone();
                    patch.extend(new);
                    tells = true;
                }
                if tells && people.is_object() && other_time(&before, &patch) {
                    patch.insert("participants".into(), guests::ask_again(&before, &people));
                }
                remote.update(id, Value::Object(patch), tells)
            }
        }
    }

    /// Only asked where nobody invites.
    fn object(_: Account, _: String) -> Result<Option<String>, Error> {
        Ok(None)
    }
}

/// How an event repeats, as the revision of JSCalendar has it that JMAP for Calendars builds on.
const RULE: &str = "recurrenceRule";
/// The same in RFC 8984: a list.
const OLD_RULES: &str = "recurrenceRules";

fn rules(event: &Value) -> Vec<Value> {
    match &event[RULE] {
        rule @ Value::Object(_) => vec![rule.clone()],
        _ => event[OLD_RULES].as_array().cloned().unwrap_or_default(),
    }
}

/// What tells when an event is, and who takes part.
const SCHEDULE: [&str; 10] = [
    "start",
    "duration",
    "timeZone",
    "showWithoutTime",
    RULE,
    OLD_RULES,
    "recurrenceOverrides",
    guests::PEOPLE[0],
    guests::PEOPLE[1],
    guests::PEOPLE[2],
];

/// Whether `patch` gives an event another time.
fn other_time(event: &Value, patch: &Map<String, Value>) -> bool {
    let of = |event: Value| {
        let found = to_event(&event, String::new(), None);
        found.map(|e| match e.time {
            cal::Time::Timed(span) => (span.start, span.end, String::new()),
            cal::Time::AllDay(days) => (0, 0, format!("{}/{}", days.start, days.end)),
        })
    };
    let mut before = event.clone();
    before["calendarIds"] = json!({ "any": true });
    let mut after = before.clone();
    for key in ["start", "duration", "timeZone", "showWithoutTime"] {
        if let Some(value) = patch.get(key) {
            after[key] = value.clone();
        }
    }
    let repeats = patch
        .get(RULE)
        .is_some_and(|new| rules(event).first() != Some(new));
    repeats || of(before) != of(after)
}

const NOT_FOUND: &str = "the event is gone";

/// The alerts each calendar gives its timed and its all-day events, unless they have their own.
type Defaults = HashMap<String, [Value; 2]>;

/// The session and the account that holds the calendars or contacts.
pub(crate) struct Remote {
    session: Session,
    pub(crate) account: String,
    capability: &'static str,
}

impl Remote {
    pub(crate) fn connect(account: &Account, capability: &'static str) -> Result<Self, Error> {
        let session = crate::session(account)?;
        let own = session.primary_accounts.get(capability).cloned();
        Ok(Self {
            account: own.unwrap_or_else(|| account.remote_id.clone()),
            session,
            capability,
        })
    }

    pub(crate) fn request(&self) -> Request {
        let mut request = Request::new();
        request.using(self.capability);
        request
    }

    pub(crate) fn send(&self, request: &Request) -> Result<Response, Error> {
        let body = crate::send(
            http::Method::Post,
            &self.session.api_url,
            Some(request.to_json()),
        )?;
        Response::parse(&body).map_err(failed)
    }

    fn event(&self, id: &str, properties: &[&str]) -> Result<Value, Error> {
        let mut request = self.request();
        let call = request.call(
            "CalendarEvent/get",
            json!({ "accountId": self.account, "ids": [id], "properties": properties }),
        );
        let found: GetResponse<Value> = self.send(&request)?.get(&call).map_err(failed)?;
        found
            .list
            .into_iter()
            .next()
            .ok_or_else(|| Error::Failed(NOT_FOUND.to_owned()))
    }

    /// The series' overrides, written back whole, as a patch into a missing map fails; and its
    /// time and people.
    fn overrides(&self, id: &str) -> Result<(Map<String, Value>, Value), Error> {
        let event = self.event(id, &SCHEDULE)?;
        let overrides = event["recurrenceOverrides"].as_object().cloned();
        Ok((overrides.unwrap_or_default(), event))
    }

    /// Changes an event; the server writes to its guests if it `tells` them.
    fn update(&self, id: &str, patch: Value, tells: bool) -> Result<(), Error> {
        let mut request = self.request();
        let call = request.call(
            "CalendarEvent/set",
            json!({ "accountId": self.account, "update": { id: patch },
                "sendSchedulingMessages": tells }),
        );
        let result: SetResponse = self.send(&request)?.get(&call).map_err(failed)?;
        match result.refused(id) {
            Some(error) => Err(refused(error.clone())),
            None => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Calendar {
    id: String,
    name: String,
    color: Option<String>,
    #[serde(default)]
    is_default: bool,
    #[serde(default)]
    my_rights: Rights,
    #[serde(default)]
    default_alerts_with_time: Value,
    #[serde(default)]
    default_alerts_without_time: Value,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Rights {
    #[serde(default)]
    may_write_own: bool,
    #[serde(default)]
    may_write_all: bool,
}

impl Calendar {
    fn defaults(&self) -> (String, [Value; 2]) {
        let timed = self.default_alerts_with_time.clone();
        let all_day = self.default_alerts_without_time.clone();
        (self.id.clone(), [timed, all_day])
    }

    fn into_wit(self) -> cal::Calendar {
        cal::Calendar {
            id: self.id,
            name: self.name,
            color: self.color,
            is_default: self.is_default,
            read_only: !(self.my_rights.may_write_own || self.my_rights.may_write_all),
        }
    }
}

/// The event properties the provider reads, of a series or of one occurrence.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Fields {
    calendar_ids: Map<String, Value>,
    title: Option<String>,
    description: Option<String>,
    location: Option<String>,
    locations: Option<Map<String, Value>>,
    start: Option<String>,
    time_zone: Option<String>,
    duration: Option<String>,
    show_without_time: Option<bool>,
    free_busy_status: Option<String>,
}

/// How many minutes before the start an alert shows, if it is one that Dockpost can show.
// ponytail: alerts at a fixed time are left alone; servers' own clients write offsets.
fn minutes(alert: &Value, length: Option<Span>) -> Option<u32> {
    if !matches!(alert["action"].as_str(), None | Some("display")) {
        return None;
    }
    let trigger = &alert["trigger"];
    let total = |s: Span| {
        let days = i64::from(s.get_weeks()) * 7 + i64::from(s.get_days());
        days * 1440 + i64::from(s.get_hours()) * 60 + s.get_minutes() + s.get_seconds() / 60
    };
    let mut offset = total(trigger["offset"].as_str()?.parse().ok()?);
    if trigger["relativeTo"] == json!("end") {
        offset += total(length?);
    }
    u32::try_from(-offset).ok()
}

/// The reminders of one occurrence, its calendar's if it says so.
fn reminders(event: &Value, defaults: &Defaults) -> Vec<u32> {
    let fields: Fields = serde_json::from_value(event.clone()).unwrap_or_default();
    let calendar = fields.calendar_ids.keys().find_map(|id| defaults.get(id));
    let alerts = match calendar {
        Some([timed, all_day]) if event["useDefaultAlerts"] == json!(true) => {
            let all = fields.show_without_time.unwrap_or(false);
            if all { all_day } else { timed }
        }
        _ => &event["alerts"],
    };
    let mut found: Vec<u32> = (alerts.as_object().into_iter().flatten())
        .filter_map(|(_, alert)| minutes(alert, span(&fields)))
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// The alerts that give an event these reminders. Of those it had, the ones Dockpost does not
/// show stay, such as emails.
fn alerts(reminders: &[u32], was: &Value) -> Value {
    let mut alerts: Map<String, Value> = (was.as_object().into_iter().flatten())
        .filter(|(_, alert)| minutes(alert, Some(Span::new())).is_none())
        .map(|(id, alert)| (id.clone(), alert.clone()))
        .collect();
    for minutes in reminders {
        let trigger = json!({ "@type": "OffsetTrigger", "offset": format!("-PT{minutes}M") });
        let alert = json!({ "@type": "Alert", "trigger": trigger, "action": "display" });
        alerts.insert(format!("dockpost-{minutes}"), alert);
    }
    Value::Object(alerts)
}

/// The occurrences of one event within `window`, overrides applied, their reminders and guests.
fn occurrences(
    event: &Value,
    window: &cal::Span,
    defaults: &Defaults,
) -> Vec<(cal::Event, Vec<u32>, Option<Meeting>)> {
    let Some(id) = event["id"].as_str() else {
        return Vec::new();
    };
    let rules = rules(event);
    if rules.is_empty() {
        return to_event(event, id.to_owned(), None)
            .filter(|e| overlaps(e, window))
            .map(|e| (e, reminders(event, defaults), guests::meeting(event, id)))
            .into_iter()
            .collect();
    }
    let overrides = event["recurrenceOverrides"].as_object();
    let mut starts = expand(event, &rules, window);
    starts.extend(
        overrides
            .into_iter()
            .flatten()
            .filter_map(|(k, _)| parse_local(k)),
    );
    starts
        .into_iter()
        .filter_map(|start| {
            let recurrence = format_local(start);
            let mut occurrence = event.clone();
            occurrence["start"] = json!(recurrence);
            if let Some(patch) = overrides.and_then(|o| o.get(&recurrence)) {
                if patch["excluded"] == json!(true) {
                    return None;
                }
                for (key, value) in patch.as_object().into_iter().flatten() {
                    // ponytail: nested patch paths (`locations/1/name`) are skipped.
                    if !key.contains('/') {
                        occurrence[key] = value.clone();
                    }
                    if key == "alerts" {
                        occurrence["useDefaultAlerts"] = json!(false);
                    }
                }
            }
            let id = (format!("{id}/{recurrence}"), Some(id.to_owned()));
            let event = to_event(&occurrence, id.0, id.1).filter(|e| overlaps(e, window))?;
            let meeting = guests::meeting(&occurrence, &event.id);
            Some((event, reminders(&occurrence, defaults), meeting))
        })
        .collect()
}

/// The local start times the rules produce from shortly before the window to its end.
fn expand(event: &Value, rules: &[Value], window: &cal::Span) -> BTreeSet<DateTime> {
    let fields: Fields = serde_json::from_value(event.clone()).unwrap_or_default();
    let Some(start) = fields.start.as_deref().and_then(parse_local) else {
        return BTreeSet::new();
    };
    let mut lines = vec![format!(
        "DTSTART;TZID={}:{}",
        zone_name(&fields),
        start.strftime("%Y%m%dT%H%M%S")
    )];
    for rule in rules {
        // The parser is strict: no null members, and `@type` present.
        let mut rule = rule.clone();
        if let Some(members) = rule.as_object_mut() {
            members.retain(|_, v| !v.is_null());
            members.insert("@type".into(), json!("RecurrenceRule"));
            for day in members
                .get_mut("byDay")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                day["@type"] = json!("NDay");
            }
        }
        match from_jscal(&rule.to_string()) {
            Ok(rrule) => lines.push(format!("RRULE:{rrule}")),
            Err(_) => return BTreeSet::from([start]),
        }
    }
    let options = Options::default()
        .with_compat(Compat::rfc8984())
        .with_multiple_rrules(MultipleRrules::Union);
    let Ok(set) = RecurrenceSet::parse_with(&lines.join("\n"), &options) else {
        return BTreeSet::from([start]);
    };
    // Starts this far back still reach into the window.
    let length = span(&fields).map_or(0, |s| {
        s.get_weeks() as i64 * 7 * 86_400 + s.get_days() as i64 * 86_400 + 86_400
    });
    let found = set.between_keys(window.start / 1000 - length, window.end / 1000);
    found
        .unwrap_or_default()
        .iter()
        .filter_map(|occurrence| match occurrence {
            Occurrence::Zoned(zoned) => Some(zoned.datetime()),
            _ => None,
        })
        .collect()
}

/// One occurrence in the core's terms, or `None` for an event without a usable start.
fn to_event(event: &Value, id: String, series: Option<String>) -> Option<cal::Event> {
    let fields: Fields = serde_json::from_value(event.clone()).ok()?;
    let start = parse_local(fields.start.as_deref()?)?;
    let length = span(&fields)?;
    let all_day = fields.show_without_time.unwrap_or(false);
    let time = if all_day {
        let days = (length.get_weeks() * 7 + length.get_days()).max(1);
        let end = start.date().checked_add(Span::new().days(days)).ok()?;
        cal::Time::AllDay(cal::Days {
            start: start.date().to_string(),
            end: end.to_string(),
        })
    } else {
        // Days in a duration are calendar days, the rest exact time (RFC 8984).
        let begin = zoned(start, &fields)?;
        let end = begin.checked_add(length).ok()?;
        cal::Time::Timed(cal::Span {
            start: begin.timestamp().as_millisecond(),
            end: end.timestamp().as_millisecond(),
        })
    };
    let location = fields.location.or_else(|| {
        fields
            .locations?
            .values()
            .find_map(|l| l["name"].as_str().map(str::to_owned))
    });
    Some(cal::Event {
        id,
        calendar: fields
            .calendar_ids
            .into_iter()
            .find(|(_, on)| *on == json!(true))
            .map(|(id, _)| id)?,
        series,
        title: fields.title.unwrap_or_default(),
        location: location.unwrap_or_default(),
        description: fields.description.unwrap_or_default(),
        time,
        time_zone: fields.time_zone.filter(|_| !all_day),
        busy: fields.free_busy_status.as_deref() != Some("free"),
    })
}

fn overlaps(event: &cal::Event, window: &cal::Span) -> bool {
    let midnight = |date: &str| {
        let date = date.parse::<Date>().ok()?;
        let zoned = date.to_zoned_datetime(TimeZone::UTC).ok()?;
        Some(zoned.timestamp().as_millisecond())
    };
    let (start, end) = match &event.time {
        cal::Time::Timed(span) => (Some(span.start), Some(span.end)),
        cal::Time::AllDay(days) => (midnight(&days.start), midnight(&days.end)),
    };
    start
        .zip(end)
        .is_some_and(|(s, e)| s < window.end && e > window.start)
}

/// The JSCalendar properties for `details`, for a new event or a patch.
fn fields(details: &Details) -> Map<String, Value> {
    let (start, length, all_day, time_zone) = match &details.time {
        cal::Time::AllDay(days) => {
            let date = |d: &str| d.parse::<Date>().ok();
            let n = date(&days.start)
                .zip(date(&days.end))
                .and_then(|(s, e)| s.until(e).ok())
                .map_or(1, |span| span.get_days().max(1));
            (
                format!("{}T00:00:00", days.start),
                format!("P{n}D"),
                true,
                Value::Null,
            )
        }
        cal::Time::Timed(span) => {
            let name = details
                .time_zone
                .as_deref()
                .filter(|name| TimeZone::get(name).is_ok())
                .unwrap_or("UTC");
            let start = Timestamp::from_millisecond(span.start)
                .ok()
                .zip(TimeZone::get(name).ok())
                .map(|(at, tz)| format_local(at.to_zoned_datetime(tz).datetime()))
                .unwrap_or_default();
            let seconds = (span.end - span.start).max(0) / 1000;
            (start, format!("PT{seconds}S"), false, json!(name))
        }
    };
    let locations = if details.location.is_empty() {
        Value::Null
    } else {
        json!({ "1": { "@type": "Location", "name": details.location } })
    };
    let Value::Object(fields) = json!({
        "calendarIds": { details.calendar.as_str(): true },
        "title": details.title,
        "description": details.description,
        "locations": locations,
        "start": start,
        "duration": length,
        "showWithoutTime": all_day,
        "timeZone": time_zone,
        "freeBusyStatus": if details.busy { "busy" } else { "free" },
    }) else {
        unreachable!("a JSON object literal")
    };
    fields
}

fn rule(recurrence: &cal::Recurrence) -> Value {
    let frequency = match recurrence.frequency {
        cal::Frequency::Daily => "daily",
        cal::Frequency::Weekly => "weekly",
        cal::Frequency::Monthly => "monthly",
        cal::Frequency::Yearly => "yearly",
    };
    json!({
        "@type": "RecurrenceRule",
        "frequency": frequency,
        "interval": recurrence.interval.max(1),
        "count": recurrence.count,
        "until": recurrence.until.as_ref().map(|d| format!("{d}T23:59:59")),
    })
}

/// The series ID and, for an occurrence, its recurrence ID.
fn split(event: &str) -> (&str, Option<&str>) {
    match event.split_once('/') {
        Some((id, recurrence)) => (id, Some(recurrence)),
        None => (event, None),
    }
}

/// The event's zone; floating times are read as UTC.
fn zone_name(fields: &Fields) -> &str {
    fields
        .time_zone
        .as_deref()
        .filter(|name| TimeZone::get(name).is_ok())
        .unwrap_or("UTC")
}

/// A local time in the event's zone; one skipped by a DST change moves on by the gap.
fn zoned(local: DateTime, fields: &Fields) -> Option<ZonedDateTime> {
    let tz = TimeZone::get(zone_name(fields)).ok()?;
    local.to_zoned_datetime(tz).ok()
}

/// The event's duration, `PT0S` when it has none.
fn span(fields: &Fields) -> Option<Span> {
    fields.duration.as_deref().unwrap_or("PT0S").parse().ok()
}

fn parse_local(text: &str) -> Option<DateTime> {
    text.parse().ok()
}

fn format_local(local: DateTime) -> String {
    local.strftime(LOCAL).to_string()
}

fn local(value: &Value) -> Option<DateTime> {
    value.as_str().and_then(parse_local)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(utc: &str) -> i64 {
        let local = parse_local(utc).unwrap();
        local
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_millisecond()
    }

    fn window() -> cal::Span {
        cal::Span {
            start: ms("2026-12-01T00:00:00"),
            end: ms("2027-01-31T00:00:00"),
        }
    }

    fn occurrences(event: &Value, window: &cal::Span) -> Vec<cal::Event> {
        let found = super::occurrences(event, window, &Defaults::new());
        found.into_iter().map(|(event, ..)| event).collect()
    }

    #[test]
    fn reads_and_writes_reminders() {
        let alert = |offset: &str, action: &str| json!({ "trigger": { "@type": "OffsetTrigger", "offset": offset }, "action": action });
        let email = alert("-PT1H", "email");
        let mut event = json!({
            "id": "c", "calendarIds": { "b": true }, "start": "2026-12-14T10:00:00",
            "timeZone": "Europe/Berlin", "duration": "PT45M",
            "recurrenceRules": [{ "frequency": "weekly", "count": 2 }],
            "alerts": { "1": alert("-P1DT15M", "display"), "2": alert("PT0S", "display"),
                "3": alert("PT5M", "display"), "4": email },
            "recurrenceOverrides": { "2026-12-21T10:00:00": { "alerts": {} } }
        });
        let default = [json!({ "1": alert("-PT10M", "display") }), Value::Null];
        let defaults = Defaults::from([("b".to_owned(), default)]);
        let read = |event: &Value| -> Vec<Vec<u32>> {
            let found = super::occurrences(event, &window(), &defaults);
            found.into_iter().map(|(_, minutes, _)| minutes).collect()
        };

        assert_eq!(read(&event), [vec![0, 1455], vec![]]);
        event["useDefaultAlerts"] = json!(true);
        assert_eq!(read(&event), [vec![10], vec![]]);
        event["useDefaultAlerts"] = json!(false);

        let written = alerts(
            &[90],
            &json!({ "1": alert("-PT5M", "display"), "4": email }),
        );
        assert_eq!(written["4"], email);
        assert!(written["1"].is_null());
        event["alerts"] = written;
        assert_eq!(read(&event)[0], [90]);
        event["alerts"]["dockpost-90"]["trigger"]["relativeTo"] = json!("end");
        assert_eq!(read(&event)[0], [45]);
    }

    #[test]
    fn expands_a_series_with_its_overrides() {
        let event = json!({
            "id": "c", "calendarIds": { "b": true }, "title": "Standup",
            "start": "2026-12-14T10:00:00", "timeZone": "Europe/Berlin", "duration": "PT15M",
            "recurrenceRule": { "frequency": "weekly", "count": 4 },
            "recurrenceRules": [{ "frequency": "daily" }],
            "recurrenceOverrides": {
                "2026-12-21T10:00:00": { "excluded": true },
                "2026-12-28T10:00:00": { "title": "Retro", "start": "2026-12-28T11:00:00" }
            }
        });

        let found = occurrences(&event, &window());

        let ids: Vec<_> = found.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "c/2026-12-14T10:00:00",
                "c/2026-12-28T10:00:00",
                "c/2027-01-04T10:00:00"
            ]
        );
        assert_eq!(found[1].title, "Retro");
        let cal::Time::Timed(span) = &found[1].time else {
            panic!("timed")
        };
        // 11:00 in Berlin in winter is 10:00 UTC; 15 minutes long.
        assert_eq!(span.start, ms("2026-12-28T10:00:00"));
        assert_eq!(span.end - span.start, 15 * 60 * 1000);
        assert_eq!(found[0].series.as_deref(), Some("c"));
    }

    #[test]
    fn keeps_local_time_across_daylight_saving() {
        let event = json!({
            "id": "w", "calendarIds": { "b": true }, "start": "2027-03-22T09:00:00",
            "timeZone": "Europe/Berlin", "duration": "PT1H",
            "recurrenceRules": [{ "frequency": "weekly", "byDay": [{ "day": "mo" }], "until": "2027-04-05T23:59:59" }]
        });
        let window = cal::Span {
            start: ms("2027-03-01T00:00:00"),
            end: ms("2027-05-01T00:00:00"),
        };

        let starts: Vec<i64> = occurrences(&event, &window)
            .iter()
            .map(|e| match &e.time {
                cal::Time::Timed(s) => s.start,
                _ => 0,
            })
            .collect();

        // 09:00 Berlin is 08:00 UTC before 28 March and 07:00 UTC after.
        assert_eq!(
            starts,
            [
                ms("2027-03-22T08:00:00"),
                ms("2027-03-29T07:00:00"),
                ms("2027-04-05T07:00:00")
            ]
        );
    }

    #[test]
    fn reads_all_day_events_and_drops_those_outside_the_window() {
        let holiday = json!({
            "id": "d", "calendarIds": { "b": true }, "title": "Holiday",
            "start": "2026-12-24T00:00:00", "showWithoutTime": true, "duration": "P3D",
            "freeBusyStatus": "free", "locations": { "1": { "name": "Home" } }
        });
        let old = json!({ "id": "o", "calendarIds": { "b": true }, "start": "2020-01-01T09:00:00", "duration": "PT1H" });

        let found = occurrences(&holiday, &window());

        assert!(
            matches!(&found[0].time, cal::Time::AllDay(d) if d.start == "2026-12-24" && d.end == "2026-12-27")
        );
        assert!(!found[0].busy);
        assert_eq!(found[0].location, "Home");
        assert!(occurrences(&old, &window()).is_empty());
    }

    #[test]
    fn writes_details_in_the_event_zone() {
        let details = Details {
            calendar: "b".into(),
            title: "Lunch".into(),
            location: String::new(),
            description: String::new(),
            time: cal::Time::Timed(cal::Span {
                start: ms("2026-12-16T11:00:00"),
                end: ms("2026-12-16T12:30:00"),
            }),
            time_zone: Some("Europe/Berlin".into()),
            busy: true,
            recurrence: None,
        };

        let fields = fields(&details);

        assert_eq!(fields["start"], "2026-12-16T12:00:00");
        assert_eq!(fields["duration"], "PT5400S");
        assert_eq!(fields["timeZone"], "Europe/Berlin");
    }
}
