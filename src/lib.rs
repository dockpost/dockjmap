//! The built-in JMAP provider. It compiles to a WebAssembly component
//! (`wasm32-wasip2`) that the core runs in its add-on host, and reaches the
//! server only through the core's `http` interface.

use std::collections::HashMap;

use dockpost_jmap::{
    CallId, ChangesResponse, Draft, EmailAddress, EmailBody, EmailBodyPart, EmailQuery,
    EmailSummary, EmailUpdate, GetResponse, Identity, Mailbox, QueryResponse, ReplyHeaders,
    Request, Response, Sent, Session, SetResponse,
};
use dockpost_model::{self as model, AccountId};
use serde::{Deserialize, Serialize};

wit_bindgen::generate!({
    inline: "
        package dockpost:jmap;
        world jmap {
            include dockpost:provider/groupware-provider@1.16.0;
            export dockpost:provider/mail-html@1.16.0;
            export dockpost:provider/mail-attachments@1.16.0;
            export dockpost:provider/mail-files@1.16.0;
            export dockpost:provider/mail-recipients@1.16.0;
            export dockpost:provider/mail-headers@1.16.0;
            export dockpost:provider/mail-bodies@1.16.0;
            export dockpost:provider/mail-search@1.16.0;
            export dockpost:provider/mail-embedded@1.16.0;
            export dockpost:provider/mail-folders@1.16.0;
            export dockpost:provider/mail-rules@1.16.0;
            export dockpost:provider/calendar-reminders@1.16.0;
            export dockpost:provider/mail-headers-many@1.16.0;
            export dockpost:provider/contacts-store@1.16.0;
            export dockpost:provider/mail-find@1.16.0;
            export dockpost:provider/mail-source@1.16.0;
            export dockpost:provider/mail-invitations@1.16.0;
            export dockpost:provider/mail-answers@1.16.0;
            export dockpost:provider/mail-senders@1.16.0;
            export dockpost:provider/calendar-files@1.16.0;
            export dockpost:provider/calendar-guests@1.16.0;
        }
    ",
    path: "wit",
    world: "dockpost:jmap/jmap",
    generate_all,
});

mod calendar;
mod contacts;
mod guests;
mod invitations;
mod sieve;
mod tasks;

use dockpost::provider::http;
use exports::dockpost::provider::account::{self, SignedIn};
use exports::dockpost::provider::mail_attachments::Attachment;
use exports::dockpost::provider::mail_embedded::Image;
use exports::dockpost::provider::mail_files as files;
use exports::dockpost::provider::mail_find::{self as find, Query};
use exports::dockpost::provider::mail_headers as headers;
use exports::dockpost::provider::mail_recipients::{self as recipients, Addressees};
use exports::dockpost::provider::mail_source::{self as source, Location};
use exports::dockpost::provider::mail_store::{self as store, Account, Changes, Error, States};

/// Emails fetched per round, newest first, until all are: 500 is what servers allow at least.
const PAGE: u64 = 500;

/// The most of one body part, as for a body asked for alone.
const MAX_BODY_BYTES: u64 = 4 << 20;

struct Jmap;

/// Redirects followed to the session, all on the origin signed in at.
const MAX_REDIRECTS: usize = 5;

impl account::Guest for Jmap {
    /// Fetches the session, following redirects on its origin. An account without mail
    /// offers nothing, which the core turns down.
    fn sign_in(server: String) -> Result<SignedIn, account::Error> {
        let invalid = || account::Error::Failed(format!("{server} is not a URL"));
        let mut url = url::Url::parse(&server).map_err(|_| invalid())?;
        if url.path() == "/" {
            url.set_path("/.well-known/jmap");
        }
        for _ in 0..=MAX_REDIRECTS {
            let request = http::Request {
                method: http::Method::Get,
                url: url.to_string(),
                headers: Vec::new(),
                body: None,
            };
            let response = patiently(&request).map_err(|error| match error {
                http::Error::NotPermitted(reason) => account::Error::NotPermitted(reason),
                http::Error::Failed(reason) => account::Error::Unreachable(reason),
            })?;
            match response.status {
                200 => return signed_in(&response.body, url.as_str()),
                301 | 302 | 303 | 307 | 308 => {
                    let next = (response.headers.iter())
                        .find(|(name, _)| name == "location")
                        .and_then(|(_, location)| url.join(location).ok())
                        .ok_or(account::Error::Failed("a redirect without a target".into()))?;
                    if next.origin() != url.origin() {
                        return Err(account::Error::Redirected(next.to_string()));
                    }
                    url = next;
                }
                401 | 403 => return Err(account::Error::Unauthorized),
                status @ (429 | 500..) => {
                    return Err(account::Error::Unreachable(format!(
                        "the server answered HTTP {status}"
                    )));
                }
                status => {
                    return Err(account::Error::Failed(format!(
                        "the server answered HTTP {status}"
                    )));
                }
            }
        }
        Err(account::Error::Failed(
            "the server redirected too many times".into(),
        ))
    }
}

fn signed_in(body: &str, server: &str) -> Result<SignedIn, account::Error> {
    let session = Session::parse(body).map_err(|e| account::Error::Failed(e.to_string()))?;
    // Some servers answer rejected credentials with an anonymous session.
    if session.username.is_empty() {
        return Err(account::Error::Unauthorized);
    }
    let mail = session.mail_account();
    Ok(SignedIn {
        remote_id: mail
            .as_ref()
            .map(|m| m.remote_id.clone())
            .unwrap_or_default(),
        name: mail
            .as_ref()
            .map_or_else(|| session.username.clone(), |m| m.name.clone()),
        server: server.to_owned(),
        contracts: mail.map(|m| m.contracts).unwrap_or_default(),
    })
    .map(|mut signed_in| {
        let offers_tasks = signed_in.contracts.iter().any(|c| c == "tasks.store");
        if !signed_in.contracts.is_empty() && !offers_tasks && tasks::served(server) {
            signed_in.contracts.push("tasks.store".to_owned());
        }
        signed_in
    })
}

impl store::Guest for Jmap {
    fn sync(account: Account, states: States) -> Result<Changes, Error> {
        let session = session(&account)?;
        let remote = account.remote_id.as_str();
        let mut request = Request::new();
        let mailbox_calls = plan_mailboxes(&mut request, remote, states.mailboxes.as_deref());
        let progress = states.emails.as_deref().map(Progress::parse);
        let email_calls = plan_emails(&mut request, remote, progress.as_ref());
        let older_calls = progress
            .as_ref()
            .and_then(|p| p.next)
            .map(|next| plan_page(&mut request, remote, next));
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
        if let Some(calls) = older_calls {
            apply_older(
                &response,
                calls,
                progress.and_then(|p| p.next),
                &mut changes,
            )?;
        }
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

    fn save_draft(account: Account, message: store::Outgoing) -> Result<String, Error> {
        save_draft(&account, &message, None)
    }

    fn submit(account: Account, message: store::Outgoing) -> Result<(), Error> {
        submit(&account, &message, None)
    }

    fn remove(account: Account, email: String) -> Result<(), Error> {
        let session = session(&account)?;
        let mut request = Request::new();
        let call = request.email_create(&account.remote_id, None, std::slice::from_ref(&email));
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let result: SetResponse = Response::parse(&body)
            .and_then(|r| r.get(&call))
            .map_err(failed)?;
        match result.destroy_refused(&email) {
            Some(error) => Err(refused(error.clone())),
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

impl exports::dockpost::provider::mail_html::Guest for Jmap {
    fn save_draft(
        account: Account,
        message: store::Outgoing,
        html: String,
    ) -> Result<String, Error> {
        save_draft(&account, &message, Some(html))
    }

    fn submit(account: Account, message: store::Outgoing, html: String) -> Result<(), Error> {
        submit(&account, &message, Some(html))
    }
}

fn save_draft(
    account: &Account,
    message: &store::Outgoing,
    html: Option<String>,
) -> Result<String, Error> {
    let context = Context::load(account, message)?;
    let mut request = Request::new();
    let email = context.draft(message, html).to_email(&context.drafts);
    let call = request.email_create(&account.remote_id, Some(email), &replaced(message));
    let result: SetResponse = context.call(request, &call)?;
    // A replaced draft that is gone was changed elsewhere: both versions stay.
    result.created_id("new").map_err(refused)
}

fn submit(account: &Account, message: &store::Outgoing, html: Option<String>) -> Result<(), Error> {
    let context = Context::load(account, message)?;
    let Some(unsent) = context.unsent(&message.message_id)? else {
        return Ok(());
    };
    if let Some(earlier) = unsent.first() {
        return context.send(earlier, None, &[]);
    }
    let email = context.draft(message, html).to_email(&context.drafts);
    context.send("#new", Some(email), &replaced(message))
}

/// What a submission with files remembers between its uploads.
#[derive(Debug, Serialize, Deserialize)]
struct Uploads {
    url: String,
    /// The blobs of the files uploaded so far, in order.
    blobs: Vec<String>,
}

impl files::Guest for Jmap {
    /// Uploads the files one by one (RFC 8620, section 6.1), then sends the message.
    fn submit(
        account: Account,
        message: store::Outgoing,
        html: Option<String>,
        files: Vec<files::File>,
        answer: Option<files::Answer>,
    ) -> Result<files::Step, Error> {
        let uploads = match answer {
            Some(answer) => uploaded(answer)?,
            None => {
                let context = Context::load(&account, &message)?;
                if context.unsent(&message.message_id)?.is_none() {
                    return Ok(files::Step::Sent);
                }
                let account = percent_encode(&account.remote_id);
                Uploads {
                    url: context.session.upload_url.replace("{accountId}", &account),
                    blobs: Vec::new(),
                }
            }
        };
        if let Some(file) = files.get(uploads.blobs.len()) {
            return Ok(files::Step::Upload(files::Upload {
                method: "POST".to_owned(),
                url: uploads.url.clone(),
                headers: vec![("content-type".to_owned(), file.media_type.clone())],
                body: vec![files::Part::Bytes(files::Range {
                    index: uploads.blobs.len() as u32,
                    start: 0,
                    end: file.size,
                })],
                state: serde_json::to_string(&uploads).map_err(failed)?,
            }));
        }
        let context = Context::load(&account, &message)?;
        // Drafts an earlier attempt left may lack files: this message replaces them.
        let Some(mut obsolete) = context.unsent(&message.message_id)? else {
            return Ok(files::Step::Sent);
        };
        obsolete.extend(replaced(&message));
        obsolete.sort();
        obsolete.dedup();
        let mut email = context.draft(&message, html).to_email(&context.drafts);
        email["attachments"] = attachments(&files, &uploads.blobs);
        context.send("#new", Some(email), &obsolete)?;
        Ok(files::Step::Sent)
    }
}

impl recipients::Guest for Jmap {
    fn recipients(account: Account, email: String) -> Result<Option<Addressees>, Error> {
        let session = session(&account)?;
        let mut request = Request::new();
        request.using(dockpost_jmap::MAIL);
        let call = request.call(
            "Email/get",
            serde_json::json!({
                "accountId": account.remote_id,
                "ids": [email],
                "properties": ["to", "cc", "bcc", "replyTo"],
            }),
        );
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let result: GetResponse<Headers> = Response::parse(&body)
            .and_then(|r| r.get(&call))
            .map_err(failed)?;
        Ok(result.list.into_iter().next().map(Headers::into_addressees))
    }
}

/// An email's address headers, each `null` if the email has none (RFC 8621, section 4.1.3).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Headers {
    to: Option<Vec<EmailAddress>>,
    cc: Option<Vec<EmailAddress>>,
    bcc: Option<Vec<EmailAddress>>,
    reply_to: Option<Vec<EmailAddress>>,
}

impl Headers {
    fn into_addressees(self) -> Addressees {
        let list = |addresses: Option<Vec<EmailAddress>>| {
            (addresses.into_iter().flatten())
                .map(|a| store::Address {
                    name: a.name,
                    email: a.email,
                })
                .collect()
        };
        Addressees {
            to: list(self.to),
            cc: list(self.cc),
            bcc: list(self.bcc),
            reply_to: list(self.reply_to),
        }
    }
}

impl headers::Guest for Jmap {
    fn headers(
        account: Account,
        email: String,
        names: Vec<String>,
    ) -> Result<Vec<(String, String)>, Error> {
        let mut found = headers_of(&account, &[email], &names)?;
        Ok(found.pop().map(|(_, headers)| headers).unwrap_or_default())
    }
}

type RawHeaders = Vec<(String, String)>;

impl exports::dockpost::provider::mail_headers_many::Guest for Jmap {
    fn headers(
        account: Account,
        emails: Vec<String>,
        names: Vec<String>,
    ) -> Result<Vec<(String, RawHeaders)>, Error> {
        headers_of(&account, &emails, &names)
    }
}

fn headers_of(
    account: &Account,
    emails: &[String],
    names: &[String],
) -> Result<Vec<(String, RawHeaders)>, Error> {
    let session = session(account)?;
    let headers = names.iter().map(|n| format!("header:{n}:all"));
    let properties: Vec<_> = headers.chain(["id".to_owned()]).collect();
    let mut request = Request::new();
    request.using(dockpost_jmap::MAIL);
    let call = request.call(
        "Email/get",
        serde_json::json!({
            "accountId": account.remote_id,
            "ids": emails,
            "properties": properties,
        }),
    );
    let body = send(
        http::Method::Post,
        &session.api_url,
        Some(request.to_json()),
    )?;
    let result: GetResponse<serde_json::Value> = Response::parse(&body)
        .and_then(|r| r.get(&call))
        .map_err(failed)?;
    let with_id = |email: &serde_json::Value| {
        let id = email["id"].as_str()?.to_owned();
        Some((id, raw_headers(email)))
    };
    Ok(result.list.iter().filter_map(with_id).collect())
}

/// The `header:<name>:all` properties of an email, each a list of raw values (RFC 8621,
/// section 4.1.3).
fn raw_headers(email: &serde_json::Value) -> Vec<(String, String)> {
    let properties = email.as_object().into_iter().flatten();
    properties
        .filter_map(|(key, values)| Some((key.strip_prefix("header:")?, values.as_array()?)))
        .flat_map(|(key, values)| {
            let name = key.split(':').next().unwrap_or(key);
            (values.iter())
                .filter_map(|v| v.as_str())
                .map(move |v| (name.to_owned(), v.to_owned()))
        })
        .collect()
}

/// The uploads so far, with the blob the server's answer names.
impl exports::dockpost::provider::mail_bodies::Guest for Jmap {
    fn bodies(
        account: Account,
        emails: Vec<String>,
    ) -> Result<Vec<(String, store::MessageBody)>, Error> {
        let session = session(&account)?;
        let mut request = Request::new();
        request.using(dockpost_jmap::MAIL);
        let call = request.call(
            "Email/get",
            serde_json::json!({
                "accountId": account.remote_id,
                "ids": emails,
                "properties": ["id", "htmlBody", "textBody", "bodyValues"],
                "fetchHTMLBodyValues": true,
                "fetchTextBodyValues": true,
                "maxBodyValueBytes": MAX_BODY_BYTES,
            }),
        );
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let result: GetResponse<EmailBody> = Response::parse(&body)
            .and_then(|r| r.get(&call))
            .map_err(failed)?;
        let body = |body: EmailBody| {
            let (html, text) = (body.html(), body.text());
            (body.id, store::MessageBody { html, text })
        };
        Ok(result.list.into_iter().map(body).collect())
    }
}

impl exports::dockpost::provider::mail_search::Guest for Jmap {
    fn search(
        account: Account,
        words: Vec<String>,
        limit: u32,
    ) -> Result<Vec<store::Email>, Error> {
        let conditions = (words.iter())
            .map(|word| serde_json::json!({ "text": word }))
            .collect();
        newest(&account, conditions, limit)
    }
}

impl find::Guest for Jmap {
    fn find(account: Account, query: Query, limit: u32) -> Result<Vec<store::Email>, Error> {
        newest(&account, conditions(&query)?, limit)
    }
}

/// The query as `Email/query` conditions (RFC 8621, section 4.4.1).
fn conditions(query: &Query) -> Result<Vec<serde_json::Value>, Error> {
    use serde_json::json;
    let mut all = Vec::new();
    for (field, words) in [
        ("text", &query.words),
        ("from", &query.from),
        ("subject", &query.subject),
    ] {
        all.extend(words.iter().map(|word| json!({ field: word })));
    }
    all.extend(query.to.iter().map(|word| {
        json!({ "operator": "OR", "conditions": [{ "to": word }, { "cc": word }, { "bcc": word }] })
    }));
    if let Some(mailbox) = &query.mailbox {
        all.push(json!({ "inMailbox": mailbox }));
    }
    for (field, ms) in [("after", query.since), ("before", query.before)] {
        if let Some(ms) = ms {
            let at = occur::jiff::Timestamp::from_millisecond(ms).map_err(failed)?;
            all.push(json!({ field: at.to_string() }));
        }
    }
    if query.has_attachment {
        all.push(json!({ "hasAttachment": true }));
    }
    Ok(all)
}

impl source::Guest for Jmap {
    fn source(account: Account, email: String) -> Result<Option<Location>, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Whole {
            blob_id: String,
        }
        let session = session(&account)?;
        let mut request = Request::new();
        request.using(dockpost_jmap::MAIL);
        let call = request.call(
            "Email/get",
            serde_json::json!({
                "accountId": account.remote_id,
                "ids": [email],
                "properties": ["id", "blobId"],
            }),
        );
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let result: GetResponse<Whole> = Response::parse(&body)
            .and_then(|r| r.get(&call))
            .map_err(failed)?;
        Ok(result.list.first().map(|whole| {
            let blob = &whole.blob_id;
            Location::Url(blob_url(&session, &account.remote_id, blob))
        }))
    }
}

/// The newest emails that meet all conditions.
fn newest(
    account: &Account,
    conditions: Vec<serde_json::Value>,
    limit: u32,
) -> Result<Vec<store::Email>, Error> {
    let session = session(account)?;
    let mut request = Request::new();
    request.using(dockpost_jmap::MAIL);
    let query = request.call(
        "Email/query",
        serde_json::json!({
            "accountId": account.remote_id,
            "filter": { "operator": "AND", "conditions": conditions },
            "sort": [{ "property": "receivedAt", "isAscending": false }],
            "limit": limit,
        }),
    );
    let get =
        request.email_get_summaries(&account.remote_id, query.reference("Email/query", "/ids"));
    let body = send(
        http::Method::Post,
        &session.api_url,
        Some(request.to_json()),
    )?;
    let response = Response::parse(&body).map_err(failed)?;
    // Its IDs come in the order asked for, the emails in any.
    let found: Found = response.get(&query).map_err(failed)?;
    let emails: GetResponse<EmailSummary> = response.get(&get).map_err(failed)?;
    let mut emails: Vec<_> = emails.list.into_iter().map(email).collect();
    emails.sort_by_key(|e| found.ids.iter().position(|id| *id == e.id));
    Ok(emails)
}

#[derive(Deserialize)]
struct Found {
    ids: Vec<String>,
}

fn uploaded(answer: files::Answer) -> Result<Uploads, Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Blob {
        blob_id: String,
    }
    match answer.status {
        413 => {
            let reason = "a file is larger than the server accepts";
            return Err(Error::Failed(reason.to_owned()));
        }
        // Such as Stalwart's upload quota; the core tries again later.
        429 => {
            let reason = "the server takes no more uploads for now";
            return Err(Error::Unreachable(reason.to_owned()));
        }
        _ => {}
    }
    let body = accepted(answer.status, answer.body)?;
    let blob: Blob = serde_json::from_str(&body).map_err(failed)?;
    let mut uploads: Uploads = serde_json::from_str(&answer.state).map_err(failed)?;
    uploads.blobs.push(blob.blob_id);
    Ok(uploads)
}

/// The `attachments` of the `Email/set` create object (RFC 8621, section 4.6).
fn attachments(files: &[files::File], blobs: &[String]) -> serde_json::Value {
    files
        .iter()
        .zip(blobs)
        .map(|(file, blob)| {
            serde_json::json!({
                "blobId": blob,
                "type": file.media_type,
                "name": file.name,
                "disposition": "attachment",
            })
        })
        .collect()
}

export!(Jmap);

/// How far the emails are synced, as the core keeps it between syncs.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Progress {
    /// The server's `Email` state.
    state: String,
    /// Where the next page of older emails starts, until all are there.
    next: Option<u64>,
}

impl Progress {
    /// Before version 0.8.0 the core kept the server's state alone, and no older emails.
    fn parse(kept: &str) -> Self {
        serde_json::from_str(kept).unwrap_or_else(|_| Self {
            state: kept.to_owned(),
            next: Some(0),
        })
    }

    fn kept(&self) -> Option<String> {
        Some(serde_json::to_string(self).expect("a string and a number"))
    }
}

/// Where the page after one at `position` starts, which held `got` of `total` emails, or `None`
/// after the last. If emails were `destroyed` since the page before, the ones after them
/// moved up and may have slipped past: it starts that much earlier.
fn page_after(position: u64, got: u64, total: Option<u64>, destroyed: u64) -> Option<u64> {
    if destroyed > 0 && position > 0 {
        return Some(position.saturating_sub(destroyed));
    }
    let next = position + got;
    (got > 0 && total.is_none_or(|total| next < total)).then_some(next)
}

struct PageCalls {
    query: CallId,
    get: CallId,
}

fn plan_page(request: &mut Request, account: &str, position: u64) -> PageCalls {
    let query = EmailQuery {
        position,
        limit: PAGE,
        ..EmailQuery::default()
    };
    let query = request.email_query(account, &query);
    let get = request.email_get_summaries(account, query.reference("Email/query", "/ids"));
    PageCalls { query, get }
}

/// Adds a page of older emails to a round of changes, which come first: they count what was
/// destroyed, and say when everything starts over.
fn apply_older(
    response: &Response,
    calls: PageCalls,
    position: Option<u64>,
    out: &mut Changes,
) -> Result<(), Error> {
    let Some(kept) = out.states.emails.as_deref() else {
        return Ok(());
    };
    let mut progress = Progress::parse(kept);
    let query: QueryResponse = response.get(&calls.query).map_err(failed)?;
    let page: GetResponse<EmailSummary> = response.get(&calls.get).map_err(failed)?;
    out.emails.extend(page.list.into_iter().map(email));
    progress.next = page_after(
        position.unwrap_or(0),
        query.ids.len() as u64,
        query.total,
        out.removed_emails.len() as u64,
    );
    out.more |= progress.next.is_some();
    out.states.emails = progress.kept();
    Ok(())
}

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

enum EmailCalls {
    First(PageCalls),
    Changes {
        changes: CallId,
        created: CallId,
        updated: CallId,
    },
}

fn plan_emails(request: &mut Request, account: &str, progress: Option<&Progress>) -> EmailCalls {
    let Some(progress) = progress else {
        return EmailCalls::First(plan_page(request, account, 0));
    };
    request.using(MAIL);
    // Without a limit, a server refuses to hand out the emails of more changes than it allows.
    let changes = request.call(
        "Email/changes",
        serde_json::json!({ "accountId": account, "sinceState": progress.state, "maxChanges": PAGE }),
    );
    let created =
        request.email_get_summaries(account, changes.reference("Email/changes", "/created"));
    let updated =
        request.email_get_summaries(account, changes.reference("Email/changes", "/updated"));
    EmailCalls::Changes {
        changes,
        created,
        updated,
    }
}

fn apply_mailboxes(response: &Response, calls: Calls, out: &mut Changes) -> Result<(), Error> {
    match calls {
        Calls::Full(get) => {
            let result: GetResponse<dockpost_jmap::Mailbox> = response.get(&get).map_err(failed)?;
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
                let result: GetResponse<dockpost_jmap::Mailbox> =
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

fn apply_emails(response: &Response, calls: EmailCalls, out: &mut Changes) -> Result<(), Error> {
    match calls {
        EmailCalls::First(PageCalls { query, get }) => {
            let query: QueryResponse = response.get(&query).map_err(failed)?;
            let result: GetResponse<EmailSummary> = response.get(&get).map_err(failed)?;
            out.emails = result.list.into_iter().map(email).collect();
            let progress = Progress {
                state: result.state,
                next: page_after(0, query.ids.len() as u64, query.total, 0),
            };
            out.more |= progress.next.is_some();
            out.states.emails = progress.kept();
        }
        EmailCalls::Changes {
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
            let progress = Progress {
                state: changes.new_state,
                next: None,
            };
            out.states.emails = progress.kept();
            out.more |= changes.has_more_changes;
        }
    }
    Ok(())
}

/// The changes, or `None` when the server can no longer compute them from our state.
fn changes_or_reset(response: &Response, call: &CallId) -> Result<Option<ChangesResponse>, Error> {
    match response.get(call) {
        Ok(changes) => Ok(Some(changes)),
        Err(dockpost_jmap::Error::Method { kind, .. }) if kind == "cannotCalculateChanges" => {
            Ok(None)
        }
        Err(error) => Err(failed(error)),
    }
}

impl exports::dockpost::provider::mail_attachments::Guest for Jmap {
    fn attachments(account: Account, email: String) -> Result<Vec<Attachment>, Error> {
        let session = session(&account)?;
        let parts = parts(&session, &account, &email)?.attachments;
        Ok((parts.into_iter())
            .filter_map(|part| attachment(&session, &account, part))
            .collect())
    }
}

impl exports::dockpost::provider::mail_embedded::Guest for Jmap {
    fn images(account: Account, email: String) -> Result<Vec<Image>, Error> {
        let session = session(&account)?;
        let parts = parts(&session, &account, &email)?;
        Ok((parts.images().into_iter())
            .filter_map(|(content_id, part)| {
                let file = attachment(&session, &account, part)?;
                Some(Image { content_id, file })
            })
            .collect())
    }
}

/// The parts of an email that are files.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Parts {
    #[serde(default)]
    attachments: Vec<EmailBodyPart>,
    /// Images between texts are here, and not always among the attachments (RFC 8621, 4.1.4).
    #[serde(default)]
    html_body: Vec<EmailBodyPart>,
}

impl Parts {
    /// The images with a content ID, each once.
    fn images(self) -> Vec<(String, EmailBodyPart)> {
        let mut found: Vec<(String, EmailBodyPart)> = Vec::new();
        for part in self.attachments.into_iter().chain(self.html_body) {
            let Some(id) = &part.cid else { continue };
            let id = id.trim_matches(['<', '>', ' ']).to_owned();
            let image = part.media_type.to_ascii_lowercase().starts_with("image/");
            if image && found.iter().all(|(known, _)| *known != id) {
                found.push((id, part));
            }
        }
        found
    }
}

fn parts(session: &Session, account: &Account, email: &str) -> Result<Parts, Error> {
    let mut request = Request::new();
    request.using(dockpost_jmap::MAIL);
    let call = request.call(
        "Email/get",
        serde_json::json!({
            "accountId": account.remote_id,
            "ids": [email],
            "properties": ["attachments", "htmlBody"],
            "bodyProperties": ["partId", "blobId", "size", "name", "type", "disposition", "cid"],
        }),
    );
    let body = send(
        http::Method::Post,
        &session.api_url,
        Some(request.to_json()),
    )?;
    let result: GetResponse<Parts> = Response::parse(&body)
        .and_then(|r| r.get(&call))
        .map_err(failed)?;
    Ok(result.list.into_iter().next().unwrap_or_default())
}

fn attachment(session: &Session, account: &Account, part: EmailBodyPart) -> Option<Attachment> {
    let blob = part.blob_id.clone()?;
    Some(Attachment {
        url: download_url(&session.download_url, &account.remote_id, &blob, &part),
        id: part.part_id.unwrap_or(blob),
        name: part.name,
        media_type: part.media_type,
        size: part.size,
    })
}

/// The session's `downloadUrl` template filled in (RFC 8620, section 2).
fn download_url(template: &str, account: &str, blob: &str, part: &EmailBodyPart) -> String {
    template
        .replace("{accountId}", &percent_encode(account))
        .replace("{blobId}", &percent_encode(blob))
        .replace("{type}", &percent_encode(&part.media_type))
        .replace(
            "{name}",
            &percent_encode(part.name.as_deref().unwrap_or("attachment")),
        )
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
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
    send_with(method, url, Vec::new(), body)
}

fn send_with(
    method: http::Method,
    url: &str,
    headers: Vec<(String, String)>,
    body: Option<String>,
) -> Result<String, Error> {
    let request = http::Request {
        method,
        url: url.to_owned(),
        headers,
        body,
    };
    let response = patiently(&request).map_err(|error| match error {
        http::Error::NotPermitted(url) => Error::NotPermitted(url),
        http::Error::Failed(reason) => Error::Unreachable(reason),
    })?;
    accepted(response.status, response.body)
}

/// Calls methods `dockpost-jmap` has no types for, in one request, and returns their answers. An
/// error, or an object that a `/set` refused, fails the whole.
fn methods(
    session: &Session,
    using: &[&str],
    calls: &[(&str, serde_json::Value)],
) -> Result<Vec<serde_json::Value>, Error> {
    let mut all = vec!["urn:ietf:params:jmap:core"];
    all.extend(using);
    let calls: Vec<_> = (calls.iter().enumerate())
        .map(|(i, (name, arguments))| serde_json::json!([name, arguments, i.to_string()]))
        .collect();
    let request = serde_json::json!({ "using": all, "methodCalls": calls });
    let request = http::Request {
        method: http::Method::Post,
        url: session.api_url.clone(),
        headers: Vec::new(),
        body: Some(request.to_string()),
    };
    let response = patiently(&request).map_err(|error| match error {
        http::Error::NotPermitted(url) => Error::NotPermitted(url),
        http::Error::Failed(reason) => Error::Unreachable(reason),
    })?;
    if response.status == 400 && !is_busy(response.status, &response.body) {
        // A problem of the whole request, such as an unknown capability (RFC 8620, 3.6.1).
        return Err(Error::Failed(response.body));
    }
    let body = accepted(response.status, response.body)?;
    answers(&body)
}

fn answers(body: &str) -> Result<Vec<serde_json::Value>, Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Answers {
        method_responses: Vec<(String, serde_json::Value, String)>,
    }
    let answers: Answers = serde_json::from_str(body).map_err(failed)?;
    let mut done = Vec::new();
    for (name, answer, _) in answers.method_responses {
        if name == "error" {
            return Err(refused(serde_json::from_value(answer).map_err(failed)?));
        }
        for kind in ["notCreated", "notUpdated", "notDestroyed"] {
            let error = answer[kind].as_object().and_then(|o| o.values().next());
            if let Some(error) = error {
                return Err(refused(
                    serde_json::from_value(error.clone()).map_err(failed)?,
                ));
            }
        }
        done.push(answer);
    }
    Ok(done)
}

/// A blob's content as text.
fn download(session: &Session, account: &str, blob: &str) -> Result<String, Error> {
    send(http::Method::Get, &blob_url(session, account, blob), None)
}

/// Where a blob of text is downloaded.
fn blob_url(session: &Session, account: &str, blob: &str) -> String {
    (session.download_url)
        .replace("{accountId}", &percent_encode(account))
        .replace("{blobId}", &percent_encode(blob))
        .replace("{type}", "text%2Fplain")
        .replace("{name}", "text")
}

const MAIL: &str = "urn:ietf:params:jmap:mail";

/// Changes one mailbox.
fn update_mailbox(
    account: &Account,
    mailbox: &str,
    change: &serde_json::Value,
) -> Result<(), Error> {
    let session = session(account)?;
    let set = serde_json::json!({ "accountId": account.remote_id, "update": { mailbox: change } });
    methods(&session, &[MAIL], &[("Mailbox/set", set)]).map(drop)
}

impl exports::dockpost::provider::mail_folders::Guest for Jmap {
    fn create(account: Account, name: String, parent: Option<String>) -> Result<String, Error> {
        let session = session(&account)?;
        // Other programs list only the folders the user subscribed to.
        let new = serde_json::json!({ "name": name, "parentId": parent, "isSubscribed": true });
        let set = serde_json::json!({ "accountId": account.remote_id, "create": { "new": new } });
        let answers = methods(&session, &[MAIL], &[("Mailbox/set", set)])?;
        let id = answers[0]["created"]["new"]["id"].as_str();
        id.map(str::to_owned).ok_or_else(|| failed("no ID"))
    }

    fn rename(account: Account, mailbox: String, name: String) -> Result<(), Error> {
        update_mailbox(&account, &mailbox, &serde_json::json!({ "name": name }))
    }

    fn reparent(
        account: Account,
        mailbox: String,
        parent: Option<String>,
    ) -> Result<String, Error> {
        update_mailbox(
            &account,
            &mailbox,
            &serde_json::json!({ "parentId": parent }),
        )?;
        Ok(mailbox)
    }

    fn remove(account: Account, mailbox: String) -> Result<(), Error> {
        let session = session(&account)?;
        let get = serde_json::json!({
            "accountId": account.remote_id, "properties": ["id", "parentId"],
        });
        let answers = methods(&session, &[MAIL], &[("Mailbox/get", get)])?;
        let folders: Vec<Placed> =
            serde_json::from_value(answers[0]["list"].clone()).map_err(failed)?;
        // One call each: a folder goes only once those in it are gone.
        let calls: Vec<_> = (innermost_first(&folders, &mailbox).into_iter())
            .map(|id| {
                let set = serde_json::json!({
                    "accountId": account.remote_id, "destroy": [id], "onDestroyRemoveEmails": true,
                });
                ("Mailbox/set", set)
            })
            .collect();
        if calls.is_empty() {
            return Ok(());
        }
        methods(&session, &[MAIL], &calls).map(drop)
    }
}

/// Where a folder is.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Placed {
    id: String,
    parent_id: Option<String>,
}

/// A folder and all in it, each after those it holds; nothing if it is gone.
fn innermost_first<'a>(folders: &'a [Placed], top: &str) -> Vec<&'a str> {
    let mut found: Vec<&str> = (folders.iter())
        .filter(|f| f.id == top)
        .map(|f| f.id.as_str())
        .collect();
    let mut next = 0;
    while let Some(parent) = found.get(next).copied() {
        for folder in folders {
            let inside = folder.parent_id.as_deref() == Some(parent);
            if inside && !found.contains(&folder.id.as_str()) {
                found.push(&folder.id);
            }
        }
        next += 1;
    }
    found.reverse();
    found
}

/// Whether the server only wants fewer requests at once (RFC 8620, section 3.6.1). Many take four.
fn is_busy(status: u16, body: &str) -> bool {
    status == 400 && body.contains("urn:ietf:params:jmap:error:limit")
}

/// Sends a request, and again after a moment while the server is busy with the account's others.
fn patiently(request: &http::Request) -> Result<http::Response, http::Error> {
    for _ in 0..20 {
        let response = http::send(request)?;
        if !is_busy(response.status, &response.body) {
            return Ok(response);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    http::send(request)
}

/// The body of a successful answer.
fn accepted(status: u16, body: String) -> Result<String, Error> {
    match status {
        200 | 201 => Ok(body),
        401 | 403 => Err(Error::Unauthorized),
        429 | 500.. => Err(Error::Unreachable(format!(
            "the server answered HTTP {status}"
        ))),
        // Tried again later, not refused for good.
        status if is_busy(status, &body) => Err(Error::Unreachable("the server is busy".into())),
        status => Err(Error::Failed(format!("the server answered HTTP {status}"))),
    }
}

/// What sending and saving drafts need: where drafts and sent mail go, and who sends.
struct Context {
    account: Account,
    session: Session,
    drafts: String,
    sent: String,
    identity: Identity,
    reply: Option<ReplyHeaders>,
}

impl Context {
    fn load(account: &Account, message: &store::Outgoing) -> Result<Self, Error> {
        let session = session(account)?;
        let remote = account.remote_id.as_str();
        let mut request = Request::new();
        let mailboxes = request.mailbox_get(remote);
        let identities = request.identity_get(remote);
        let reply = message
            .reply_to_email
            .as_deref()
            .map(|id| request.email_get_reply_headers(remote, id));
        let body = send(
            http::Method::Post,
            &session.api_url,
            Some(request.to_json()),
        )?;
        let response = Response::parse(&body).map_err(failed)?;
        let mailboxes: GetResponse<Mailbox> = response.get(&mailboxes).map_err(failed)?;
        let role = |role: &str| {
            mailboxes
                .list
                .iter()
                .find(|m| m.role.as_deref() == Some(role))
                .map(|m| m.id.clone())
                .ok_or_else(|| Error::Failed(format!("the account has no {role} folder")))
        };
        let identities: GetResponse<Identity> = response.get(&identities).map_err(failed)?;
        // What signing in may have named the account.
        let named = session.accounts.get(remote).map(|a| a.name.as_str());
        let own = [Some(session.username.as_str()), named];
        let identity = sending_as(identities.list, message.from.as_ref(), &own)?;
        let reply = match reply {
            Some(call) => {
                let found: GetResponse<ReplyHeaders> = response.get(&call).map_err(failed)?;
                found.list.into_iter().next()
            }
            None => None,
        };
        Ok(Self {
            account: account.clone(),
            drafts: role("drafts")?,
            sent: role("sent")?,
            session,
            identity,
            reply,
        })
    }

    /// The message as JMAP creates it; with `html`, `text` is its plain-text alternative.
    fn draft(&self, message: &store::Outgoing, html: Option<String>) -> Draft {
        let list = |addresses: &[store::Address]| {
            addresses
                .iter()
                .map(|a| EmailAddress {
                    name: a.name.clone(),
                    email: a.email.clone(),
                })
                .collect()
        };
        let (in_reply_to, references) = self
            .reply
            .as_ref()
            .map(|r| r.for_reply())
            .unwrap_or_default();
        let name = Some(self.identity.name.clone()).filter(|n| !n.is_empty());
        Draft {
            message_id: message.message_id.clone(),
            from: vec![EmailAddress {
                name,
                email: self.identity.email.clone(),
            }],
            to: list(&message.to),
            cc: list(&message.cc),
            bcc: list(&message.bcc),
            subject: message.subject.clone(),
            text: message.text.clone(),
            html,
            in_reply_to,
            references,
        }
    }

    fn call<T: serde::de::DeserializeOwned>(
        &self,
        request: Request,
        call: &CallId,
    ) -> Result<T, Error> {
        let body = send(
            http::Method::Post,
            &self.session.api_url,
            Some(request.to_json()),
        )?;
        Response::parse(&body)
            .and_then(|r| r.get(call))
            .map_err(failed)
    }

    /// The drafts earlier attempts to send this message left, or `None` if one got
    /// further than its answer did: the message is out.
    fn unsent(&self, message_id: &str) -> Result<Option<Vec<String>>, Error> {
        let remote = self.account.remote_id.as_str();
        let mut request = Request::new();
        let (_, find) = request.email_find_message_id(remote, message_id);
        let found: GetResponse<Sent> = self.call(request, &find)?;
        let mut drafts = Vec::new();
        for earlier in found.list {
            if !earlier.is_draft() {
                return Ok(None);
            }
            let mut request = Request::new();
            let query = request.email_submission_query(remote, &earlier.id);
            let submissions: QueryResponse = self.call(request, &query)?;
            if !submissions.ids.is_empty() {
                return Ok(None);
            }
            drafts.push(earlier.id);
        }
        Ok(Some(drafts))
    }

    /// Creates `email` if given (as `#new`), submits `email_id` and destroys `destroy`.
    fn send(
        &self,
        email_id: &str,
        email: Option<serde_json::Value>,
        destroy: &[String],
    ) -> Result<(), Error> {
        let remote = self.account.remote_id.as_str();
        let mut request = Request::new();
        let create = request.email_create(remote, email.clone(), destroy);
        let submit = request.email_submit(
            remote,
            &self.identity.id,
            email_id,
            &self.drafts,
            &self.sent,
        );
        let body = send(
            http::Method::Post,
            &self.session.api_url,
            Some(request.to_json()),
        )?;
        let response = Response::parse(&body).map_err(failed)?;
        if email.is_some() {
            let created: SetResponse = response.get(&create).map_err(failed)?;
            created.created_id("new").map_err(refused)?;
        }
        let submitted: SetResponse = response.get(&submit).map_err(failed)?;
        submitted.created_id("send").map(drop).map_err(refused)
    }
}

/// The server draft a message replaces, as a list for `Email/set`'s `destroy`.
fn replaced(message: &store::Outgoing) -> Vec<String> {
    message.draft.iter().cloned().collect()
}

fn refused(error: dockpost_jmap::SetError) -> Error {
    Error::Failed(format!(
        "the server refused ({}): {}",
        error.kind,
        error.description.as_deref().unwrap_or("no reason given")
    ))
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

// The model mapping lives in `dockpost-jmap`; the account is filled in by the core.
fn mailbox(mailbox: dockpost_jmap::Mailbox) -> store::Mailbox {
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

/// The identity with the sender's address, under the name the user chose, if any. Only for the
/// account's own address the first one will do: a server may have no identity for the name one
/// signs in with. For any other, the message would go out from an address nobody chose.
fn sending_as(
    identities: Vec<Identity>,
    from: Option<&store::Address>,
    own: &[Option<&str>],
) -> Result<Identity, Error> {
    let at = match from {
        None => 0,
        Some(from) => identities
            .iter()
            .position(|i| i.email.eq_ignore_ascii_case(&from.email))
            .or_else(|| {
                let same = |name: &&str| name.eq_ignore_ascii_case(&from.email);
                own.iter().flatten().any(same).then_some(0)
            })
            .ok_or_else(|| {
                Error::Failed(format!("the server does not send from {}", from.email))
            })?,
    };
    let mut identity = (identities.into_iter().nth(at))
        .ok_or_else(|| Error::Failed("the account has no identity to send as".to_owned()))?;
    if let Some(name) = from.and_then(|from| from.name.clone()) {
        identity.name = name;
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_of_older_emails_end_at_the_last_and_skip_none() {
        assert_eq!(page_after(0, 500, Some(1200), 0), Some(500));
        assert_eq!(page_after(1000, 200, Some(1200), 0), None);
        assert_eq!(page_after(500, 0, None, 0), None);
        // Two of the first 500 are gone: the page asked for at 500 began two too late.
        assert_eq!(page_after(500, 500, Some(1198), 2), Some(498));
    }

    #[test]
    fn a_query_becomes_one_condition_per_part() {
        let query = Query {
            words: vec!["budget".to_owned()],
            from: vec!["maria".to_owned()],
            to: vec!["jane".to_owned()],
            subject: Vec::new(),
            mailbox: Some("m1".to_owned()),
            since: Some(1_790_812_800_000),
            before: None,
            has_attachment: true,
        };
        assert_eq!(
            serde_json::Value::from(conditions(&query).unwrap()),
            serde_json::json!([
                { "text": "budget" },
                { "from": "maria" },
                { "operator": "OR", "conditions": [{ "to": "jane" }, { "cc": "jane" }, { "bcc": "jane" }] },
                { "inMailbox": "m1" },
                { "after": "2026-10-01T00:00:00Z" },
                { "hasAttachment": true },
            ])
        );
    }

    #[test]
    fn a_busy_server_is_asked_again_and_a_refusal_is_final() {
        let limit =
            r#"{"type":"urn:ietf:params:jmap:error:limit","limit":"maxConcurrentRequests"}"#;
        let answer = |body: &str| accepted(400, body.to_owned());
        assert!(matches!(answer(limit), Err(Error::Unreachable(_))));
        assert!(matches!(answer("{}"), Err(Error::Failed(_))));
    }

    #[test]
    fn a_state_from_before_older_emails_starts_their_first_page() {
        let old = Progress::parse("sabc");
        assert_eq!((old.state.as_str(), old.next), ("sabc", Some(0)));
        let done = Progress {
            state: "s2".to_owned(),
            next: None,
        };
        assert_eq!(Progress::parse(&done.kept().unwrap()), done);
    }

    #[test]
    fn fills_in_the_download_url_template() {
        let part: EmailBodyPart = serde_json::from_value(serde_json::json!({
            "partId": "2", "blobId": "b/1", "size": 4, "name": "Q1 report.pdf",
            "type": "application/pdf", "disposition": "attachment", "cid": null
        }))
        .unwrap();
        let template =
            "https://jmap.example.com/download/{accountId}/{blobId}/{name}?accept={type}";

        assert_eq!(
            download_url(template, "A1", "b/1", &part),
            "https://jmap.example.com/download/A1/b%2F1/Q1%20report.pdf?accept=application%2Fpdf"
        );
    }

    #[test]
    fn images_with_a_content_id_are_embedded_once_each() {
        let part = |id: &str, kind: &str, cid: Option<&str>| {
            serde_json::json!({
                "partId": id, "blobId": id, "size": 4, "name": null,
                "type": kind, "disposition": null, "cid": cid
            })
        };
        let parts: Parts = serde_json::from_value(serde_json::json!({
            "attachments": [
                part("2", "image/png", Some("<logo@example.com>")),
                part("3", "application/pdf", Some("report@example.com")),
                part("4", "image/png", None)
            ],
            "htmlBody": [
                part("1", "text/html", None),
                part("2", "image/png", Some("logo@example.com")),
                part("5", "image/gif", Some("line@example.com"))
            ]
        }))
        .unwrap();

        let images = parts.images();

        let found: Vec<_> = (images.iter())
            .map(|(cid, part)| (cid.as_str(), part.part_id.as_deref().unwrap()))
            .collect();
        assert_eq!(
            found,
            [("logo@example.com", "2"), ("line@example.com", "5")]
        );
    }

    #[test]
    fn raw_headers_come_with_their_names() {
        let email = serde_json::json!({
            "id": "e1", "header:List-Unsubscribe:all": [" <https://example.com/u>"],
            "header:List-Unsubscribe-Post:all": []
        });

        let found = raw_headers(&email);

        let expected = ("List-Unsubscribe", " <https://example.com/u>");
        assert_eq!(found, [(expected.0.to_owned(), expected.1.to_owned())]);
    }

    #[test]
    fn missing_address_headers_are_empty_lists() {
        let headers: Headers = serde_json::from_value(serde_json::json!({
            "id": "e1", "to": [{ "name": null, "email": "to@example.com" }],
            "cc": [{ "name": "Joe", "email": "joe@example.com" }], "bcc": null
        }))
        .unwrap();

        let found = headers.into_addressees();

        assert_eq!(found.to[0].email, "to@example.com");
        assert_eq!(found.cc[0].name.as_deref(), Some("Joe"));
        assert!(found.bcc.is_empty() && found.reply_to.is_empty());
    }

    #[test]
    fn each_upload_adds_its_blob() {
        let answer = |status, body: &str| files::Answer {
            state: r#"{"url":"https://jmap.example.com/upload/A1/","blobs":["b1"]}"#.to_owned(),
            status,
            headers: Vec::new(),
            body: body.to_owned(),
        };
        let file = |name: &str| files::File {
            name: name.to_owned(),
            media_type: "text/plain".to_owned(),
            size: 1,
        };

        let uploads = uploaded(answer(201, r#"{"accountId":"A1","blobId":"b2"}"#)).unwrap();
        let listed = attachments(&[file("a.txt"), file("b.txt")], &uploads.blobs);

        assert_eq!(listed[0]["blobId"], "b1");
        assert_eq!(listed[1]["blobId"], "b2");
        assert_eq!(listed[1]["name"], "b.txt");
        assert!(matches!(uploaded(answer(413, "")), Err(Error::Failed(_))));
        assert!(matches!(
            uploaded(answer(429, "")),
            Err(Error::Unreachable(_))
        ));
    }

    #[test]
    fn sends_under_the_chosen_name_with_the_identity_of_the_address() {
        let identity = |id: &str, email: &str| Identity {
            id: id.to_owned(),
            name: "From the server".to_owned(),
            email: email.to_owned(),
        };
        let identities = vec![
            identity("1", "first@example.com"),
            identity("2", "Jane@example.com"),
        ];
        let from = |email: &str| store::Address {
            name: Some("Jane Doe".to_owned()),
            email: email.to_owned(),
        };
        let picked = |from: Option<store::Address>| {
            let identity =
                sending_as(identities.clone(), from.as_ref(), &[Some("me@example.com")]).unwrap();
            (identity.id, identity.name)
        };
        let pair = |id: &str, name: &str| (id.to_owned(), name.to_owned());

        assert_eq!(picked(None), pair("1", "From the server"));
        assert_eq!(
            picked(Some(from("jane@example.com"))),
            pair("2", "Jane Doe")
        );
        assert_eq!(
            picked(Some(from("Me@example.com"))),
            pair("1", "Jane Doe"),
            "the account's own address"
        );
        let other = from("alias@example.com");
        assert!(sending_as(identities.clone(), Some(&other), &[]).is_err());
        assert!(sending_as(Vec::new(), None, &[]).is_err());
    }

    #[test]
    fn a_folder_goes_after_those_it_holds() {
        let folder = |id: &str, parent: Option<&str>| Placed {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
        };
        let folders = [
            folder("c", Some("b")),
            folder("a", None),
            folder("b", Some("a")),
            folder("other", None),
        ];

        assert_eq!(innermost_first(&folders, "a"), ["c", "b", "a"]);
        assert!(innermost_first(&folders, "gone").is_empty());
    }

    #[test]
    fn a_refused_object_fails_the_call() {
        let refused = r#"{"methodResponses": [["Mailbox/set", {"created": null,
            "notCreated": {"new": {"type": "invalidProperties", "description": "taken"}}}, "0"]]}"#;
        let error = answers(refused).unwrap_err();
        assert!(matches!(error, Error::Failed(reason) if reason.contains("taken")));
    }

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
