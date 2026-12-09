//! The built-in JMAP provider. It compiles to a WebAssembly component
//! (`wasm32-wasip2`) that the core runs in its add-on host, and reaches the
//! server only through the core's `http` interface.

use std::collections::HashMap;

use serde::Deserialize;
use stillpost_jmap::{
    CallId, ChangesResponse, EmailBody, EmailQuery, EmailSummary, EmailUpdate, GetResponse,
    Request, Response, Session, SetResponse,
};
use stillpost_model::{self as model, AccountId};

wit_bindgen::generate!({ world: "provider", path: "../../wit" });

use exports::stillpost::mail::store::{self, Account, Changes, Error, States};
use stillpost::mail::http;

/// The newest emails fetched on the first sync; older ones are loaded on demand.
const INITIAL_EMAILS: u64 = 500;

struct Jmap;

impl store::Guest for Jmap {
    fn sync(account: Account, states: States) -> Result<Changes, Error> {
        let session = session(&account)?;
        let remote = account.remote_id.as_str();
        let mut request = Request::new();
        let mailbox_calls = plan_mailboxes(&mut request, remote, states.mailboxes.as_deref());
        let email_calls = plan_emails(&mut request, remote, states.emails.as_deref());
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let response = Response::parse(&body).map_err(failed)?;

        let mut changes = Changes {
            mailboxes_complete: false,
            mailboxes: Vec::new(),
            removed_mailboxes: Vec::new(),
            emails_reset: false,
            emails: Vec::new(),
            removed_emails: Vec::new(),
            states,
            more: false,
        };
        apply_mailboxes(&response, mailbox_calls, &mut changes)?;
        apply_emails(&response, email_calls, &mut changes)?;
        Ok(changes)
    }

    fn body(account: Account, email: String) -> Result<Option<store::MessageBody>, Error> {
        let session = session(&account)?;
        let mut request = Request::new();
        let call = request.email_get_body(&account.remote_id, &email);
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let result: GetResponse<EmailBody> = Response::parse(&body)
            .and_then(|r| r.get(&call))
            .map_err(failed)?;
        Ok(result
            .list
            .into_iter()
            .next()
            .map(|body| store::MessageBody {
                html: body.html(),
                text: body.text(),
            }))
    }

    fn update(account: Account, email: String, update: store::EmailUpdate) -> Result<(), Error> {
        let session = session(&account)?;
        let mut request = Request::new();
        let update = EmailUpdate {
            mailboxes: update.mailboxes,
            seen: update.seen,
            flagged: update.flagged,
        };
        let call = request.email_set_update(&account.remote_id, &email, &update);
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let result: SetResponse = Response::parse(&body)
            .and_then(|r| r.get(&call))
            .map_err(failed)?;
        match result.refused(&email) {
            Some(error) => Err(Error::Failed(format!(
                "the server refused the change ({}): {}",
                error.kind,
                error.description.as_deref().unwrap_or("no reason given")
            ))),
            None => Ok(()),
        }
    }

    fn push_url(account: Account) -> Result<Option<String>, Error> {
        Ok(event_source_url(&session(&account)?))
    }

    fn is_change(account: Account, event: String, data: String) -> bool {
        event == "state" && touches(&data, &account.remote_id)
    }
}

export!(Jmap);

enum Calls {
    Full(CallId),
    Changes {
        changes: CallId,
        created: CallId,
        updated: CallId,
    },
}

fn plan_mailboxes(request: &mut Request, account: &str, state: Option<&str>) -> Calls {
    let Some(state) = state else {
        return Calls::Full(request.mailbox_get(account));
    };
    let changes = request.mailbox_changes(account, state);
    let created =
        request.mailbox_get_by_reference(account, changes.reference("Mailbox/changes", "/created"));
    let updated =
        request.mailbox_get_by_reference(account, changes.reference("Mailbox/changes", "/updated"));
    Calls::Changes {
        changes,
        created,
        updated,
    }
}

fn plan_emails(request: &mut Request, account: &str, state: Option<&str>) -> Calls {
    let Some(state) = state else {
        let query = EmailQuery {
            limit: INITIAL_EMAILS,
            ..EmailQuery::default()
        };
        let query = request.email_query(account, &query);
        return Calls::Full(
            request.email_get_summaries(account, query.reference("Email/query", "/ids")),
        );
    };
    let changes = request.email_changes(account, state);
    let created =
        request.email_get_summaries(account, changes.reference("Email/changes", "/created"));
    let updated =
        request.email_get_summaries(account, changes.reference("Email/changes", "/updated"));
    Calls::Changes {
        changes,
        created,
        updated,
    }
}

fn apply_mailboxes(response: &Response, calls: Calls, out: &mut Changes) -> Result<(), Error> {
    match calls {
        Calls::Full(get) => {
            let result: GetResponse<stillpost_jmap::Mailbox> =
                response.get(&get).map_err(failed)?;
            out.mailboxes_complete = true;
            out.mailboxes = result.list.into_iter().map(mailbox).collect();
            out.states.mailboxes = Some(result.state);
        }
        Calls::Changes {
            changes,
            created,
            updated,
        } => {
            let Some(changes) = changes_or_reset(response, &changes)? else {
                out.states.mailboxes = None;
                out.more = true;
                return Ok(());
            };
            for call in [created, updated] {
                let result: GetResponse<stillpost_jmap::Mailbox> =
                    response.get(&call).map_err(failed)?;
                out.mailboxes.extend(result.list.into_iter().map(mailbox));
            }
            out.removed_mailboxes = changes.destroyed;
            out.states.mailboxes = Some(changes.new_state);
            out.more |= changes.has_more_changes;
        }
    }
    Ok(())
}

fn apply_emails(response: &Response, calls: Calls, out: &mut Changes) -> Result<(), Error> {
    match calls {
        Calls::Full(get) => {
            let result: GetResponse<EmailSummary> = response.get(&get).map_err(failed)?;
            out.emails = result.list.into_iter().map(email).collect();
            out.states.emails = Some(result.state);
        }
        Calls::Changes {
            changes,
            created,
            updated,
        } => {
            let Some(changes) = changes_or_reset(response, &changes)? else {
                out.emails_reset = true;
                out.states.emails = None;
                out.more = true;
                return Ok(());
            };
            for call in [created, updated] {
                let result: GetResponse<EmailSummary> = response.get(&call).map_err(failed)?;
                out.emails.extend(result.list.into_iter().map(email));
            }
            out.removed_emails = changes.destroyed;
            out.states.emails = Some(changes.new_state);
            out.more |= changes.has_more_changes;
        }
    }
    Ok(())
}

/// The changes, or `None` when the server can no longer compute them from our state.
fn changes_or_reset(response: &Response, call: &CallId) -> Result<Option<ChangesResponse>, Error> {
    match response.get(call) {
        Ok(changes) => Ok(Some(changes)),
        Err(stillpost_jmap::Error::Method { kind, .. }) if kind == "cannotCalculateChanges" => {
            Ok(None)
        }
        Err(error) => Err(failed(error)),
    }
}

fn session(account: &Account) -> Result<Session, Error> {
    let body = send(http::Method::Get, &account.server, None)?;
    let session = Session::parse(&body).map_err(failed)?;
    // Some servers answer rejected credentials with an anonymous session.
    if session.username.is_empty() {
        return Err(Error::Unauthorized);
    }
    Ok(session)
}

fn send(method: http::Method, url: &str, body: Option<String>) -> Result<String, Error> {
    let request = http::Request {
        method,
        url: url.to_owned(),
        body,
    };
    let response = http::send(&request).map_err(|error| match error {
        http::Error::NotPermitted(url) => Error::NotPermitted(url),
        http::Error::Failed(reason) => Error::Failed(reason),
    })?;
    match response.status {
        200 => Ok(response.body),
        401 | 403 => Err(Error::Unauthorized),
        status => Err(Error::Failed(format!("the server answered HTTP {status}"))),
    }
}

fn failed(error: impl std::fmt::Display) -> Error {
    Error::Failed(format!("unexpected server response: {error}"))
}

fn event_source_url(session: &Session) -> Option<String> {
    (!session.event_source_url.is_empty()).then(|| {
        session
            .event_source_url
            .replace("{types}", "Email,Mailbox")
            .replace("{closeafter}", "no")
            .replace("{ping}", "60")
    })
}

/// Whether a `state` event's data reports a mailbox or email change for the account.
fn touches(data: &str, remote_id: &str) -> bool {
    #[derive(Deserialize)]
    struct StateChange {
        #[serde(rename = "@type")]
        kind: String,
        changed: HashMap<String, HashMap<String, String>>,
    }
    serde_json::from_str::<StateChange>(data).is_ok_and(|change| {
        change.kind == "StateChange"
            && change
                .changed
                .get(remote_id)
                .is_some_and(|types| types.contains_key("Email") || types.contains_key("Mailbox"))
    })
}

// The model mapping lives in `stillpost-jmap`; the account is filled in by the core.
fn mailbox(mailbox: stillpost_jmap::Mailbox) -> store::Mailbox {
    let m = mailbox.into_model(&AccountId(String::new()));
    store::Mailbox {
        id: m.remote_id,
        name: m.name,
        parent: m.parent,
        role: m.role.map(|role| match role {
            model::Role::Inbox => store::Role::Inbox,
            model::Role::Archive => store::Role::Archive,
            model::Role::Drafts => store::Role::Drafts,
            model::Role::Sent => store::Role::Sent,
            model::Role::Junk => store::Role::Junk,
            model::Role::Trash => store::Role::Trash,
        }),
        sort_order: m.sort_order,
        total: m.total,
        unread: m.unread,
    }
}

fn email(email: EmailSummary) -> store::Email {
    let e = email.into_model(&AccountId(String::new()));
    let addresses = |list: Vec<model::Address>| {
        list.into_iter()
            .map(|a| store::Address {
                name: a.name,
                email: a.email,
            })
            .collect()
    };
    store::Email {
        id: e.remote_id,
        thread: e.thread,
        mailboxes: e.mailboxes,
        flags: store::Flags {
            seen: e.flags.seen,
            flagged: e.flags.flagged,
            answered: e.flags.answered,
            draft: e.flags.draft,
        },
        from: addresses(e.from),
        to: addresses(e.to),
        subject: e.subject,
        received_at: e.received_at.as_millisecond(),
        preview: e.preview,
        size: e.size,
        has_attachment: e.has_attachment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_changes_for_this_account_only() {
        let change = |account: &str, kind: &str| {
            format!(r#"{{"@type":"StateChange","changed":{{"{account}":{{"{kind}":"s2"}}}}}}"#)
        };

        assert!(touches(&change("A13824", "Email"), "A13824"));
        assert!(touches(&change("A13824", "Mailbox"), "A13824"));
        assert!(!touches(&change("A13824", "CalendarEvent"), "A13824"));
        assert!(!touches(&change("other", "Email"), "A13824"));
        assert!(!touches("not json", "A13824"));
    }
}
