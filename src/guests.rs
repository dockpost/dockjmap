//! The people of an event: its `participants` in JSCalendar, one of whom organizes it.

use serde_json::{Map, Value, json};

use crate::exports::dockpost::provider::calendar_guests::{
    Attendee, Invited, Meeting, Person, Response,
};

/// The properties that say who takes part.
pub const PEOPLE: [&str; 3] = ["participants", "organizerCalendarAddress", "isOrigin"];

fn plain(address: &str) -> String {
    let scheme = address
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("mailto:"));
    scheme.map_or(address, |_| &address[7..]).to_lowercase()
}

fn address(participant: &Value) -> Option<String> {
    let given = ["calendarAddress", "email"];
    let found = given.iter().find_map(|key| participant[key].as_str());
    let found = found.or(participant["sendTo"]["imip"].as_str()).map(plain);
    found.filter(|a| a.contains('@'))
}

fn organizer(event: &Value) -> Option<String> {
    let named = event["organizerCalendarAddress"].as_str();
    let named = named.or(event["replyTo"]["imip"].as_str()).map(plain);
    let mut all = event["participants"].as_object().into_iter().flatten();
    named.or_else(|| address(all.find(|(_, p)| p["roles"]["owner"] == true)?.1))
}

/// Who takes part in an event; `None` without guests.
pub fn meeting(event: &Value, id: &str) -> Option<Meeting> {
    let host = organizer(event);
    let (mut named, mut guests) = (None, Vec::new());
    for participant in event["participants"].as_object()?.values() {
        let Some(email) = address(participant) else {
            continue;
        };
        let name = participant["name"].as_str().filter(|n| !n.is_empty());
        let name = name.map(str::to_owned);
        if Some(&email) == host.as_ref() {
            named = name;
            continue;
        }
        guests.push(Attendee {
            person: Person { name, email },
            response: match participant["participationStatus"].as_str() {
                Some("accepted") => Response::Accepted,
                Some("tentative") => Response::Tentative,
                Some("declined") => Response::Declined,
                _ => Response::None,
            },
        });
    }
    (!guests.is_empty()).then(|| Meeting {
        event: id.to_owned(),
        organizer: host.map(|email| Person { name: named, email }),
        mine: event["isOrigin"] != false,
        guests,
    })
}

/// Whether the server has to tell guests when this event changes.
pub fn concerns_guests(event: &Value) -> bool {
    meeting(event, "").is_some_and(|m| m.mine)
}

/// The properties that give an event these guests. Those of `before` who stay keep their answers.
pub fn invite(invited: &Invited, before: &Value) -> Map<String, Value> {
    let mut patch = Map::new();
    if invited.guests.is_empty() {
        patch.insert("participants".into(), Value::Null);
        patch.insert("organizerCalendarAddress".into(), Value::Null);
        return patch;
    }
    let host = &invited.organizer;
    let mut wanted = vec![(host, true)];
    wanted.extend(invited.guests.iter().map(|g| (g, false)));
    let known = before.as_object();
    let mut participants = Map::new();
    for (n, (person, hosts)) in wanted.into_iter().enumerate() {
        let email = person.email.to_lowercase();
        let found = known.and_then(|all| {
            let mut all = all.iter();
            all.find(|(_, p)| address(p).as_ref() == Some(&email))
        });
        if let Some((id, participant)) = found {
            participants.insert(id.clone(), participant.clone());
            continue;
        }
        let mut new = json!({
            "@type": "Participant",
            "calendarAddress": format!("mailto:{}", person.email),
            "roles": { "attendee": true },
            "participationStatus": if hosts { "accepted" } else { "needs-action" },
        });
        if hosts {
            new["roles"]["owner"] = json!(true);
        } else {
            new["expectReply"] = json!(true);
        }
        if let Some(name) = &person.name {
            new["name"] = json!(name);
        }
        let taken = |id: &String| known.is_some_and(|k| k.contains_key(id));
        let mut ids = (n..).map(|n| format!("p{n}"));
        let id = ids.find(|id| !taken(id) && !participants.contains_key(id));
        participants.insert(id.unwrap_or_default(), new);
    }
    patch.insert("participants".into(), Value::Object(participants));
    let address = format!("mailto:{}", host.email);
    patch.insert("organizerCalendarAddress".into(), json!(address));
    patch
}

/// The participants with the guests' answers taken back, as they were to another time.
pub fn ask_again(event: &Value, participants: &Value) -> Value {
    let host = organizer(event);
    let mut participants = participants.clone();
    for (_, participant) in participants.as_object_mut().into_iter().flatten() {
        if address(participant) != host {
            participant["participationStatus"] = json!("needs-action");
        }
    }
    participants
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invited(guests: &[&str]) -> Invited {
        let person = |email: &str| Person {
            name: None,
            email: email.to_owned(),
        };
        Invited {
            organizer: person("Jane@example.com"),
            guests: guests.iter().map(|g| person(g)).collect(),
        }
    }

    #[test]
    fn guests_come_stay_with_their_answers_and_go() {
        let mut event = Value::Object(invite(&invited(&["sam@example.com"]), &Value::Null));
        let found = meeting(&event, "e").unwrap();
        assert!(found.mine && found.organizer.unwrap().email == "jane@example.com");
        assert_eq!(found.guests.len(), 1);

        for (_, p) in event["participants"].as_object_mut().unwrap() {
            p["participationStatus"] = json!("accepted");
        }
        let more = invited(&["alex@example.com", "Sam@example.com"]);
        let patch = Value::Object(invite(&more, &event["participants"]));
        assert_eq!(patch["participants"].as_object().unwrap().len(), 3);
        let answers = |event: &Value| -> Vec<(String, bool)> {
            let guests = meeting(event, "e").unwrap().guests.into_iter();
            let mut all: Vec<_> = guests
                .map(|g| (g.person.email, g.response == Response::Accepted))
                .collect();
            all.sort();
            all
        };
        let (sam, alex) = ("sam@example.com".to_owned(), "alex@example.com".to_owned());
        assert_eq!(answers(&patch), [(alex, false), (sam, true)]);

        let mut moved = patch.clone();
        moved["participants"] = ask_again(&patch, &patch["participants"]);
        assert!(answers(&moved).iter().all(|(_, accepted)| !accepted));
        let host = moved["participants"].as_object().unwrap().values();
        assert!(host.clone().any(|p| p["participationStatus"] == "accepted"));

        let none = invite(&invited(&[]), &patch["participants"]);
        assert!(none["participants"].is_null());
        moved["isOrigin"] = json!(false);
        assert!(concerns_guests(&patch) && !concerns_guests(&moved));
    }
}
