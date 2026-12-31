//! Contacts over JMAP (RFC 9610), whose cards are JSContact (RFC 9553). A change writes whole
//! properties back, made from the server's own with only what the user changed in them.

use dockpost_jmap::{GetResponse, QueryResponse, SetResponse};
use serde_json::{Map, Value, json};

use crate::calendar::Remote;
use crate::exports::dockpost::provider::contacts_store::{
    self, Account, AddressBook, Changes, Contact, Entry, Error, Fields, Label, Person, Postal,
};
use crate::{failed, refused};

const CONTACTS: &str = "urn:ietf:params:jmap:contacts";
/// Cards fetched at once: 500 is what servers allow at least.
const PAGE: u64 = 500;

impl contacts_store::Guest for crate::Jmap {
    /// Checks the cards' state first and fetches every card only when it moved on.
    fn sync(account: Account, state: Option<String>) -> Result<Changes, Error> {
        let remote = Remote::connect(&account, CONTACTS)?;
        let mut request = remote.request();
        let books = request.call("AddressBook/get", json!({ "accountId": remote.account }));
        let arguments = json!({ "accountId": remote.account, "ids": [] });
        let probe = request.call("ContactCard/get", arguments);
        let response = remote.send(&request)?;
        let books: GetResponse<Value> = response.get(&books).map_err(failed)?;
        let probe: GetResponse<Value> = response.get(&probe).map_err(failed)?;
        let mut changes = Changes {
            books: books.list.iter().map(book).collect(),
            contacts_reset: false,
            contacts: Vec::new(),
            removed_contacts: Vec::new(),
            // The number goes up when more of a card is read, so that all are fetched once more.
            state: Some(format!("1/{}", probe.state)),
            more: false,
        };
        if changes.state == state {
            return Ok(changes);
        }
        // ponytail: every change fetches every card; ContactCard/changes when books get large.
        changes.contacts_reset = true;
        let mut position = 0;
        loop {
            let mut request = remote.request();
            let query = json!({ "accountId": remote.account, "position": position, "limit": PAGE });
            let query = request.call("ContactCard/query", query);
            let ids = query.reference("ContactCard/query", "/ids");
            let arguments = json!({ "accountId": remote.account, "#ids": ids });
            let get = request.call("ContactCard/get", arguments);
            let response = remote.send(&request)?;
            let found: QueryResponse = response.get(&query).map_err(failed)?;
            let cards: GetResponse<Value> = response.get(&get).map_err(failed)?;
            changes.contacts.extend(cards.list.iter().filter_map(read));
            position += found.ids.len() as u64;
            // Servers may give fewer than asked for.
            if found.ids.is_empty() {
                return Ok(changes);
            }
        }
    }

    fn create(account: Account, book: String, person: Person) -> Result<String, Error> {
        let remote = Remote::connect(&account, CONTACTS)?;
        let mut card = write(&Value::Null, &person, Fields::all());
        card.insert("@type".into(), json!("Card"));
        card.insert("version".into(), json!("1.0"));
        card.insert("addressBookIds".into(), json!({ book: true }));
        card.retain(|_, value| !value.is_null());
        let mut request = remote.request();
        let arguments = json!({ "accountId": remote.account, "create": { "new": card } });
        let call = request.call("ContactCard/set", arguments);
        let result: SetResponse = remote.send(&request)?.get(&call).map_err(failed)?;
        result.created_id("new").map_err(refused)
    }

    fn update(
        account: Account,
        contact: String,
        person: Person,
        changed: Fields,
    ) -> Result<(), Error> {
        let remote = Remote::connect(&account, CONTACTS)?;
        let mut request = remote.request();
        let arguments = json!({ "accountId": remote.account, "ids": [contact] });
        let call = request.call("ContactCard/get", arguments);
        let found: GetResponse<Value> = remote.send(&request)?.get(&call).map_err(failed)?;
        let gone = || Error::Failed("the contact is gone".to_owned());
        let patch = write(found.list.first().ok_or_else(gone)?, &person, changed);
        let mut request = remote.request();
        let arguments =
            json!({ "accountId": remote.account, "update": { contact.as_str(): patch } });
        let call = request.call("ContactCard/set", arguments);
        let result: SetResponse = remote.send(&request)?.get(&call).map_err(failed)?;
        match result.refused(&contact) {
            Some(error) => Err(refused(error.clone())),
            None => Ok(()),
        }
    }

    fn remove(account: Account, contact: String) -> Result<(), Error> {
        let remote = Remote::connect(&account, CONTACTS)?;
        let mut request = remote.request();
        let arguments = json!({ "accountId": remote.account, "destroy": [contact] });
        let call = request.call("ContactCard/set", arguments);
        let result: SetResponse = remote.send(&request)?.get(&call).map_err(failed)?;
        match result.destroy_refused(&contact) {
            Some(error) if error.kind != "notFound" => Err(refused(error.clone())),
            _ => Ok(()),
        }
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_owned()
}

fn book(book: &Value) -> AddressBook {
    AddressBook {
        id: text(&book["id"]),
        name: text(&book["name"]),
        is_default: book["isDefault"] == json!(true),
        read_only: book["myRights"]["mayWrite"] == json!(false),
    }
}

/// The entries of a map such as `emails`, by their keys.
fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

/// The values of a name's or an address's components of these kinds, in their order.
fn components(value: &Value, wanted: impl Fn(&str) -> bool) -> String {
    let all = value["components"].as_array().into_iter().flatten();
    let found = all.filter(|c| c["kind"].as_str().is_some_and(&wanted));
    let found: Vec<_> = found.map(|c| text(&c["value"])).collect();
    found.join(" ").trim().to_owned()
}

/// What Dockpost shows as the street: everything smaller than a town.
fn is_street(kind: &str) -> bool {
    !["locality", "region", "postcode", "country", "separator"].contains(&kind)
}

fn label(entry: &Value) -> Label {
    if entry["features"]["mobile"] == json!(true) {
        Label::Mobile
    } else if entry["contexts"]["work"] == json!(true) {
        Label::Work
    } else if entry["contexts"]["private"] == json!(true) {
        Label::Home
    } else {
        Label::Other
    }
}

fn postal(id: &str, value: &Value) -> Postal {
    let of = |kind: &str| components(value, |k| k == kind);
    let mut address = Postal {
        id: id.to_owned(),
        label: label(value),
        street: components(value, is_street),
        postcode: of("postcode"),
        town: of("locality"),
        region: of("region"),
        country: of("country"),
    };
    if value["components"].as_array().is_none_or(Vec::is_empty) {
        address.street = text(&value["full"]);
    }
    address
}

/// `1980-02-29`, or `--02-29` without the year.
fn birthday(date: &Value) -> Option<String> {
    if let Some(utc) = date["utc"].as_str() {
        return utc.get(..10).map(str::to_owned);
    }
    let (month, day) = (date["month"].as_u64()?, date["day"].as_u64()?);
    let year = date["year"].as_u64().map(|y| format!("{y:04}"));
    Some(format!(
        "{}-{month:02}-{day:02}",
        year.as_deref().unwrap_or("-")
    ))
}

fn birth(card: &Value) -> Option<(&String, &Value)> {
    entries(&card["anniversaries"]).find(|(_, a)| a["kind"] == json!("birth"))
}

/// What says nothing about the person that Dockpost would have to mention.
const SHOWN: [&str; 17] = [
    "id",
    "uid",
    "blobId",
    "@type",
    "version",
    "kind",
    "created",
    "updated",
    "prodId",
    "addressBookIds",
    "name",
    "organizations",
    "titles",
    "emails",
    "phones",
    "addresses",
    "notes",
];

fn read(card: &Value) -> Option<Contact> {
    if card["kind"] == json!("group") {
        return None;
    }
    let first = |list: &str, name: &str| {
        let found = entries(&card[list]).next();
        found.map(|(_, v)| text(&v[name])).unwrap_or_default()
    };
    let name = &card["name"];
    let list = |list: &str, value: &str| -> Vec<Entry> {
        let entry = |(id, e): (&String, &Value)| Entry {
            id: id.clone(),
            label: label(e),
            value: text(&e[value]).trim_start_matches("tel:").to_owned(),
        };
        entries(&card[list]).map(entry).collect()
    };
    let born = birth(card);
    let mut person = Person {
        name: text(&name["full"]),
        given: components(name, |k| k == "given"),
        surname: components(name, |k| k == "surname"),
        company: first("organizations", "name"),
        job_title: first("titles", "name"),
        emails: list("emails", "address"),
        phones: list("phones", "number"),
        addresses: entries(&card["addresses"])
            .map(|(id, a)| postal(id, a))
            .collect(),
        birthday: born
            .and_then(|(_, b)| birthday(&b["date"]))
            .unwrap_or_default(),
        notes: first("notes", "note"),
    };
    let mail = || person.emails.first().map(|e| e.value.clone());
    if person.name.is_empty() {
        let named = [
            components(name, |k| k != "separator"),
            person.company.clone(),
        ];
        let named = named.into_iter().find(|n| !n.is_empty());
        person.name = named.or_else(mail).unwrap_or_default();
    }

    let count = |list: &str| entries(&card[list]).count();
    let known = |kind: &str| ["given", "surname", "separator"].contains(&kind);
    let more = entries(card).any(|(name, value)| {
        !SHOWN.contains(&name.as_str()) && name != "anniversaries" && !value.is_null()
    }) || ["organizations", "titles", "notes"]
        .iter()
        .any(|l| count(l) > 1)
        || count("anniversaries") > usize::from(!person.birthday.is_empty())
        || !components(name, |k| !known(k)).is_empty()
        || entries(&card["organizations"]).any(|(_, o)| !o["units"].is_null());
    let books = entries(&card["addressBookIds"]).find(|(_, on)| **on == json!(true));
    Some(Contact {
        id: card["id"].as_str()?.to_owned(),
        book: books.map(|(id, _)| id.clone()).unwrap_or_default(),
        person,
        more,
    })
}

/// The properties that the changed fields live in, `null` for those that are gone. All else in
/// them is as `card` has it.
fn write(card: &Value, person: &Person, changed: Fields) -> Map<String, Value> {
    let mut out = Map::new();
    if changed.contains(Fields::NAME) {
        let parts = [("given", &person.given), ("surname", &person.surname)];
        let mut name = with_components(&card["name"], &parts, &["given", "surname"]);
        name["full"] = json!(person.name);
        // The parts alone, if the full name is all that is known.
        if person.given.is_empty() && person.surname.is_empty() {
            name.as_object_mut()
                .expect("an object")
                .remove("components");
        }
        out.insert("name".into(), name);
    }
    for (field, list, name, value) in [
        (Fields::COMPANY, "organizations", "name", &person.company),
        (Fields::JOB_TITLE, "titles", "name", &person.job_title),
        (Fields::NOTES, "notes", "note", &person.notes),
    ] {
        if changed.contains(field) {
            let mut all = card[list].as_object().cloned().unwrap_or_default();
            let key = all.keys().next().cloned().unwrap_or_else(|| "1".to_owned());
            // A company without a name may still have departments.
            let kept = |old: &Value| list == "organizations" && !old["units"].is_null();
            if value.is_empty() && !all.get(&key).is_some_and(kept) {
                all.remove(&key);
            } else {
                let entry = all.entry(key).or_insert_with(|| json!({}));
                entry[name] = json!(value);
            }
            out.insert(list.into(), whole(all));
        }
    }
    if changed.contains(Fields::BIRTHDAY) {
        let mut all = card["anniversaries"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let key = birth(card).map(|(key, _)| key.clone());
        match date(&person.birthday) {
            Some(date) => {
                let key = key.unwrap_or_else(|| free(&all));
                let entry = all.entry(key).or_insert_with(|| json!({ "kind": "birth" }));
                entry["date"] = date;
            }
            None => {
                key.map(|key| all.remove(&key));
            }
        }
        out.insert("anniversaries".into(), whole(all));
    }
    for (field, list, name, wanted) in [
        (Fields::EMAILS, "emails", "address", &person.emails),
        (Fields::PHONES, "phones", "number", &person.phones),
    ] {
        if changed.contains(field) {
            let old = &card[list];
            let wanted = wanted.iter().map(|entry| {
                let mut new = labelled(&old[&entry.id], entry.label);
                if text(&new[name]).trim_start_matches("tel:") != entry.value {
                    new[name] = json!(entry.value);
                }
                (entry.id.as_str(), new)
            });
            out.insert(list.into(), keyed(old, wanted));
        }
    }
    if changed.contains(Fields::ADDRESSES) {
        let old = &card["addresses"];
        let wanted = person.addresses.iter().map(|address| {
            let before = &old[&address.id];
            let was = postal(&address.id, before);
            let mut new = labelled(before, address.label);
            let all = [
                ("name", &was.street, &address.street),
                ("locality", &was.town, &address.town),
                ("region", &was.region, &address.region),
                ("postcode", &was.postcode, &address.postcode),
                ("country", &was.country, &address.country),
            ];
            let differing = all.iter().filter(|(_, was, is)| was != is);
            let parts: Vec<_> = differing.map(|(kind, _, is)| (*kind, *is)).collect();
            if !parts.is_empty() {
                let mut kinds: Vec<_> = parts.iter().map(|(kind, _)| *kind).collect();
                if kinds.contains(&"name") {
                    kinds.push("street");
                }
                new = with_components(&new, &parts, &kinds);
                let fields = new.as_object_mut().expect("an object");
                // They say the same in another way, which is no longer true.
                for name in ["full", "coordinates", "timeZone"] {
                    fields.remove(name);
                }
                if kinds.contains(&"country") {
                    fields.remove("countryCode");
                }
            }
            (address.id.as_str(), new)
        });
        out.insert("addresses".into(), keyed(old, wanted));
    }
    out
}

/// A map of entries as a property: servers refuse empty ones.
fn whole(all: Map<String, Value>) -> Value {
    if all.is_empty() {
        Value::Null
    } else {
        Value::Object(all)
    }
}

/// A key that no entry has.
fn free(all: &Map<String, Value>) -> String {
    let mut keys = (1..).map(|n: u32| n.to_string());
    keys.find(|key| !all.contains_key(key)).expect("endless")
}

/// Entries under the keys they had, new ones under free ones.
fn keyed<'a>(old: &Value, wanted: impl Iterator<Item = (&'a str, Value)>) -> Value {
    let mut taken = old.as_object().cloned().unwrap_or_default();
    let mut all = Map::new();
    for (id, value) in wanted {
        let known = !id.is_empty() && !old[id].is_null() && !all.contains_key(id);
        let key = if known { id.to_owned() } else { free(&taken) };
        taken.insert(key.clone(), Value::Null);
        all.insert(key, value);
    }
    whole(all)
}

/// The entry with this label, and its own if it had it before.
fn labelled(old: &Value, new: Label) -> Value {
    let mut entry = if old.is_object() {
        old.clone()
    } else {
        json!({})
    };
    if old.is_object() && label(old) == new {
        return entry;
    }
    let fields = entry.as_object_mut().expect("an object");
    fields.remove("label");
    for (property, names) in [
        ("contexts", ["private", "work"]),
        ("features", ["mobile", "mobile"]),
    ] {
        let mut all = fields
            .remove(property)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        all.retain(|name, _| !names.contains(&name.as_str()));
        let name = match (property, new) {
            ("contexts", Label::Home) => Some("private"),
            ("contexts", Label::Work) => Some("work"),
            ("features", Label::Mobile) => Some("mobile"),
            _ => None,
        };
        all.extend(name.map(|name| (name.to_owned(), json!(true))));
        if !all.is_empty() {
            fields.insert(property.into(), Value::Object(all));
        }
    }
    entry
}

/// Replaces the components of these `kinds` (`street` for all that make one) by `parts`; each takes
/// the place of the first one it replaces.
fn with_components(old: &Value, parts: &[(&str, &String)], kinds: &[&str]) -> Value {
    let mut new = if old.is_object() {
        old.clone()
    } else {
        json!({})
    };
    let mut left = parts.to_vec();
    let mut all = Vec::new();
    for component in new["components"].as_array().cloned().unwrap_or_default() {
        let kind = component["kind"].as_str().unwrap_or_default();
        let street = kinds.contains(&"street") && is_street(kind);
        if !street && !kinds.contains(&kind) {
            all.push(component);
            continue;
        }
        let wanted = if street { "name" } else { kind };
        if let Some(at) = left.iter().position(|(k, _)| *k == wanted) {
            let (kind, value) = left.remove(at);
            all.push(json!({ "kind": kind, "value": value }));
        }
    }
    all.extend(
        left.iter()
            .map(|(kind, value)| json!({ "kind": kind, "value": value })),
    );
    all.retain(|c| c["value"] != json!(""));
    new["components"] = Value::Array(all);
    new
}

fn date(birthday: &str) -> Option<Value> {
    let (year, rest) = match birthday.strip_prefix("--") {
        Some(rest) => (None, rest),
        None => (birthday.get(..4)?.parse::<u32>().ok(), birthday.get(5..)?),
    };
    let (month, day) = rest.split_once('-')?;
    let (month, day) = (month.parse::<u32>().ok()?, day.parse::<u32>().ok()?);
    let mut date = json!({ "@type": "PartialDate", "month": month, "day": day });
    if let Some(year) = year {
        date["year"] = json!(year);
    }
    Some(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> Value {
        json!({
            "id": "c1", "@type": "Card", "version": "1.0", "uid": "1", "addressBookIds": { "b": true },
            "name": { "full": "Dr. Jane Doe", "isOrdered": true, "components": [
                { "kind": "title", "value": "Dr." }, { "kind": "given", "value": "Jane" },
                { "kind": "surname", "value": "Doe" } ] },
            "organizations": { "o": { "name": "Example", "units": [{ "name": "Sales" }] } },
            "emails": { "a": { "address": "jane@example.com", "contexts": { "work": true }, "pref": 1 },
                "b": { "address": "j@example.org", "label": "School" } },
            "phones": { "p": { "number": "tel:+49-1", "features": { "mobile": true, "voice": true } } },
            "addresses": { "h": { "contexts": { "private": true }, "countryCode": "DE", "components": [
                { "kind": "name", "value": "Main St" }, { "kind": "number", "value": "1" },
                { "kind": "locality", "value": "Town" }, { "kind": "country", "value": "Germany" } ] } },
            "anniversaries": { "x": { "kind": "birth", "date": { "month": 2, "day": 29 }, "place": { "full": "Town" } } },
            "media": { "m": { "kind": "photo", "uri": "data:" } },
        })
    }

    #[test]
    fn reads_a_card() {
        let contact = read(&card()).unwrap();
        let person = &contact.person;
        assert_eq!(
            [
                &person.name,
                &person.given,
                &person.surname,
                &person.company,
                &person.birthday
            ],
            ["Dr. Jane Doe", "Jane", "Doe", "Example", "--02-29"]
        );
        let labels: Vec<_> = person.emails.iter().map(|e| e.label).collect();
        assert_eq!(labels, [Label::Work, Label::Other]);
        assert_eq!(
            (person.phones[0].label, person.phones[0].value.as_str()),
            (Label::Mobile, "+49-1")
        );
        assert_eq!(
            (
                person.addresses[0].street.as_str(),
                person.addresses[0].town.as_str()
            ),
            ("Main St 1", "Town")
        );
        assert!(contact.more && contact.book == "b");
        assert!(read(&json!({ "id": "g", "kind": "group" })).is_none());
    }

    #[test]
    fn a_change_keeps_the_rest_of_each_entry() {
        let card = card();
        let mut person = read(&card).unwrap().person;
        person.surname = "Roe".into();
        person.company = String::new();
        person.birthday = "1980-02-29".into();
        person.emails[0].value = "jane@example.net".into();
        person.emails[1].label = Label::Home;
        person.emails.push(Entry {
            id: String::new(),
            label: Label::Other,
            value: "new@example.com".into(),
        });
        person.addresses[0].town = "City".into();
        person.phones.clear();

        let patch = Value::Object(write(&card, &person, Fields::all()));

        assert_eq!(patch["name"]["components"][0]["value"], "Dr.");
        assert_eq!(patch["name"]["components"][2]["value"], "Roe");
        assert_eq!(
            patch["organizations"]["o"],
            json!({ "name": "", "units": [{ "name": "Sales" }] })
        );
        assert_eq!(
            patch["emails"],
            json!({
                "a": { "address": "jane@example.net", "contexts": { "work": true }, "pref": 1 },
                "b": { "address": "j@example.org", "contexts": { "private": true } },
                "1": { "address": "new@example.com" },
            })
        );
        assert_eq!(patch["phones"], Value::Null);
        let address = &patch["addresses"]["h"];
        assert_eq!(
            (
                &address["components"][1]["value"],
                &address["components"][2]["value"]
            ),
            (&json!("1"), &json!("City"))
        );
        assert_eq!(address["countryCode"], "DE");
        assert_eq!(patch["anniversaries"]["x"]["place"]["full"], "Town");
        assert_eq!(patch["anniversaries"]["x"]["date"]["year"], 1980);
        assert_eq!(
            write(&card, &person, Fields::NOTES)
                .keys()
                .collect::<Vec<_>>(),
            ["notes"]
        );

        person.addresses[0].street = "Side St 2".into();
        let patch = Value::Object(write(&card, &person, Fields::ADDRESSES));
        assert_eq!(postal("h", &patch["addresses"]["h"]).street, "Side St 2");
    }
}
