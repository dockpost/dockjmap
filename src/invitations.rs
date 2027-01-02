//! Invitations to meetings: found in a message, answered by mail (RFC 6047), and kept in the
//! calendar over CalDAV, which takes iCalendar objects as they are.

use dockpost_jmap::{EmailBodyPart, GetResponse, Identity};
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as Header;
use mail_builder::headers::content_type::ContentType;
use mail_builder::mime::MimePart;
use serde_json::json;

use crate::dockpost::provider::http;
use crate::exports::dockpost::provider::calendar_files as objects;
use crate::exports::dockpost::provider::mail_answers::{self as answers, Answer};
use crate::exports::dockpost::provider::mail_invitations::{self as invitations, Invitation};
use crate::exports::dockpost::provider::mail_senders as senders;
use crate::exports::dockpost::provider::mail_store::{Account, Error, Outgoing};
use crate::{Context, MAIL, Parts, failed, tasks};

const SUBMISSION: &str = "urn:ietf:params:jmap:submission";
const CALENDARS: &str = "urn:ietf:params:jmap:calendars";
/// Far more than any meeting takes.
const MAX_SIZE: u64 = 1 << 20;

/// The part that is an invitation: as calendars send it, or else a file of that kind.
fn calendar_part(parts: &[EmailBodyPart]) -> Option<&EmailBodyPart> {
    let is = |part: &&EmailBodyPart, kind: &str| {
        part.size <= MAX_SIZE && part.media_type.eq_ignore_ascii_case(kind)
    };
    let first = |kind: &str| parts.iter().find(|p| is(p, kind));
    first("text/calendar").or_else(|| first("application/ics"))
}

impl invitations::Guest for crate::Jmap {
    fn find(account: Account, email: String) -> Result<Option<Invitation>, Error> {
        let session = crate::session(&account)?;
        let id = &account.remote_id;
        let asked = [
            (
                "Email/get",
                json!({
                    "accountId": id, "ids": [email], "properties": ["attachments"],
                    "bodyProperties": ["partId", "blobId", "size", "name", "type"],
                }),
            ),
            ("Identity/get", json!({ "accountId": id })),
        ];
        let answers = crate::methods(&session, &[MAIL, SUBMISSION], &asked)?;
        let [emails, identities] = <[_; 2]>::try_from(answers).map_err(|_| failed("no answer"))?;
        let emails: GetResponse<Parts> = serde_json::from_value(emails).map_err(failed)?;
        let parts = emails.list.into_iter().next().unwrap_or_default();
        let blob = calendar_part(&parts.attachments).and_then(|p| p.blob_id.as_deref());
        let Some(blob) = blob else {
            return Ok(None);
        };
        let data = crate::download(&session, id, blob)?;
        let identities: GetResponse<Identity> =
            serde_json::from_value(identities).map_err(failed)?;
        Ok(Some(Invitation {
            data,
            aliases: identities.list.into_iter().map(|i| i.email).collect(),
            served: None,
        }))
    }
}

impl senders::Guest for crate::Jmap {
    fn addresses(account: Account) -> Result<Option<Vec<String>>, Error> {
        let asked = [("Identity/get", json!({ "accountId": account.remote_id }))];
        let answers = crate::methods(&crate::session(&account)?, &[MAIL, SUBMISSION], &asked)?;
        let identities = answers.into_iter().next().unwrap_or_default();
        let identities: GetResponse<Identity> =
            serde_json::from_value(identities).map_err(failed)?;
        let addresses = identities.list.into_iter().map(|i| i.email);
        // `*@example.com` allows a whole domain, which is no address to choose.
        Ok(Some(addresses.filter(|a| !a.contains('*')).collect()))
    }
}

impl answers::Guest for crate::Jmap {
    /// JMAP cannot name a part's `method`, so the message goes up as it is and is imported.
    fn send(
        account: Account,
        _email: String,
        _answer: Answer,
        message: Outgoing,
        reply: String,
    ) -> Result<(), Error> {
        let context = Context::load(&account, &message)?;
        let Some(unsent) = context.unsent(&message.message_id)? else {
            return Ok(());
        };
        if let Some(earlier) = unsent.first() {
            return context.send(earlier, None, &[]);
        }
        let raw = mime(&context, &message, &reply)?;
        let to = crate::percent_encode(&account.remote_id);
        let url = context.session.upload_url.replace("{accountId}", &to);
        let headers = vec![("content-type".to_owned(), "message/rfc822".to_owned())];
        let uploaded = crate::send_with(http::Method::Post, &url, headers, Some(raw))?;
        let uploaded: serde_json::Value = serde_json::from_str(&uploaded).map_err(failed)?;
        let import = json!({
            "accountId": account.remote_id,
            "emails": { "new": {
                "blobId": uploaded["blobId"],
                "mailboxIds": { &context.drafts: true },
                "keywords": { "$draft": true, "$seen": true },
            } },
        });
        let done = crate::methods(&context.session, &[MAIL], &[("Email/import", import)])?;
        let id = done[0]["created"]["new"]["id"].as_str();
        let id = id.ok_or_else(|| failed("the answer was not imported"))?;
        context.send(id, None, &[])
    }
}

fn mime(context: &Context, message: &Outgoing, reply: &str) -> Result<String, Error> {
    let draft = context.draft(message, None);
    let from = draft.from.first().ok_or_else(|| failed("no sender"))?;
    let to = (draft.to.iter()).map(|a| Header::new_address(a.name.clone(), a.email.clone()));
    let mut mail = MessageBuilder::new()
        .message_id(draft.message_id.as_str())
        .date(occur::jiff::Timestamp::now().as_second())
        .from(Header::new_address(from.name.clone(), from.email.clone()))
        .to(Header::new_list(to.collect()))
        .subject(draft.subject.as_str());
    if let Some(id) = draft.in_reply_to.first() {
        mail = mail
            .in_reply_to(id.as_str())
            .references(draft.references.clone());
    }
    let calendar = ContentType::new("text/calendar")
        .attribute("method", "REPLY")
        .attribute("charset", "utf-8");
    let parts = vec![
        MimePart::new("text/plain", draft.text.as_str()),
        MimePart::new(calendar, reply),
    ];
    let mail = mail.body(MimePart::new("multipart/alternative", parts));
    mail.write_to_string().map_err(failed)
}

/// The object with this UID: its address, its text and its ETag.
fn held(account: &Account, uid: &str) -> Result<Option<(String, String, Option<String>)>, Error> {
    let wanted = (uid.replace('&', "&amp;"))
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let query = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:prop-filter name="UID"><c:text-match collation="i;octet">{wanted}</c:text-match></c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
    );
    for (href, _) in tasks::collections(account, "VEVENT")? {
        let url = tasks::absolute(account, &href)?;
        let report = http::Method::Other("REPORT".into());
        let found = tasks::dav(report, &url, Some("1"), Some(&query))?;
        for (object, data) in tasks::responses(&tasks::expect(found, 207)?)? {
            // The filter finds parts of a UID as well.
            if data.is_some_and(|data| has_uid(&data, uid)) {
                let url = tasks::absolute(account, &object)?;
                let now = tasks::dav(http::Method::Get, &url, None, None)?;
                if now.status == 404 {
                    return Ok(None);
                }
                let etag = tasks::header(&now, "etag");
                return Ok(Some((object, tasks::expect(now, 200)?, etag)));
            }
        }
    }
    Ok(None)
}

fn has_uid(data: &str, uid: &str) -> bool {
    tasks::unfold(data).iter().any(|line| {
        let (name, value) = tasks::property(line);
        name == "UID" && value.trim() == uid
    })
}

/// The address of a calendar JMAP knows by ID: CalDAV has only its name in common with that.
fn collection(account: &Account, calendar: &str) -> Result<String, Error> {
    let all = tasks::collections(account, "VEVENT")?;
    let session = crate::session(account)?;
    let get = json!({
        "accountId": account.remote_id, "ids": [calendar], "properties": ["id", "name"],
    });
    let answer = crate::methods(&session, &[CALENDARS], &[("Calendar/get", get)])?;
    let name = answer[0]["list"][0]["name"].as_str().unwrap_or_default();
    let named = all.iter().find(|(_, n)| n == name).or(all.first());
    named
        .map(|(href, _)| href.clone())
        .ok_or_else(|| Error::Failed("the server has no calendar for meetings".into()))
}

impl objects::Guest for crate::Jmap {
    fn get(account: Account, uid: String) -> Result<Option<String>, Error> {
        Ok(held(&account, &uid)?.map(|(_, data, _)| data))
    }

    fn put(account: Account, calendar: String, uid: String, data: String) -> Result<(), Error> {
        let Some((href, _, etag)) = held(&account, &uid)? else {
            let href = collection(&account, &calendar)?;
            return create(&account, &href, data);
        };
        let condition = ("if-match", etag.unwrap_or_else(|| "*".into()));
        let reply = tasks::put(&account, &href, data.clone(), condition)?;
        // A server that took the invitation in by itself does not let go of answering it
        // (RFC 6638, section 3.2.4.3): a copy of our own takes its place.
        if reply
            .body
            .contains("allowed-attendee-scheduling-object-change")
        {
            remove(&account, &href)?;
            let collection = href.rsplit_once('/').map_or("", |(folder, _)| folder);
            return create(&account, collection, data);
        }
        written(reply)
    }

    fn remove(account: Account, uid: String) -> Result<(), Error> {
        match held(&account, &uid)? {
            Some((href, _, _)) => remove(&account, &href),
            None => Ok(()),
        }
    }
}

fn create(account: &Account, collection: &str, data: String) -> Result<(), Error> {
    let name = format!("{:016x}{:016x}.ics", tasks::random(), tasks::random());
    let href = format!("{}/{name}", collection.trim_end_matches('/'));
    let condition = ("if-none-match", "*".to_owned());
    written(tasks::put(account, &href, data, condition)?)
}

fn written(reply: http::Response) -> Result<(), Error> {
    match reply.status {
        412 => Err(Error::Failed(
            "the event changed on another device; try again".into(),
        )),
        _ => tasks::expect(reply, 201).map(drop),
    }
}

/// Deletes an event and keeps the server from answering for the user.
fn remove(account: &Account, href: &str) -> Result<(), Error> {
    let reply = tasks::send(http::Request {
        method: http::Method::Delete,
        url: tasks::absolute(account, href)?,
        headers: vec![("schedule-reply".to_owned(), "F".to_owned())],
        body: None,
    })?;
    match reply.status {
        404 | 410 => Ok(()),
        _ => tasks::expect(reply, 204).map(drop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_part_calendars_send_before_a_file() {
        let part = |kind: &str, size: u64| {
            let part = json!({ "partId": kind, "blobId": "b", "size": size, "type": kind });
            serde_json::from_value::<EmailBodyPart>(part).unwrap()
        };
        let kind = |parts: &[EmailBodyPart]| calendar_part(parts).map(|p| p.media_type.clone());
        let file = part("application/ics", 9);
        assert_eq!(
            kind(&[file.clone(), part("TEXT/Calendar", 9)]).as_deref(),
            Some("TEXT/Calendar")
        );
        assert_eq!(kind(&[file]).as_deref(), Some("application/ics"));
        assert_eq!(kind(&[part("text/calendar", MAX_SIZE + 1)]), None);
    }

    #[test]
    fn a_uid_is_the_whole_one() {
        let data = "BEGIN:VEVENT\r\nUID:meeting-1\r\n 23\r\nEND:VEVENT\r\n";
        assert!(has_uid(data, "meeting-123") && !has_uid(data, "meeting-1"));
    }
}
