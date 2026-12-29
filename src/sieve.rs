//! `mail-rules` as a Sieve script (RFC 5228) managed through JMAP (RFC 9661).
//!
//! Dockpost's rules live in a script of their own, each as JSON in a comment above its code: only
//! that is read back, so other scripts are never touched. A server runs one script at a time, so
//! the one that was active before is included at the end.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::exports::dockpost::provider::mail_rules::{Guest, Rule, Rules};
use crate::exports::dockpost::provider::mail_store::{Account, Error};
use crate::{Jmap, download, failed, methods, percent_encode, send_with, session};

const SIEVE: &str = "urn:ietf:params:jmap:sieve";
/// The script's name, as other programs show it.
const NAME: &str = "dockpost";
const RULE: &str = "# rule ";
const INCLUDES: &str = "# includes ";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Kept {
    id: u32,
    enabled: bool,
    from: Vec<String>,
    to: Vec<String>,
    subject: Vec<String>,
    move_to: Option<String>,
    mark_seen: bool,
}

#[derive(Debug, Default, PartialEq)]
struct Script {
    rules: Vec<Kept>,
    /// The script that was active before.
    includes: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    id: String,
    name: Option<String>,
    blob_id: String,
    is_active: bool,
}

/// A string or list of strings as Sieve writes them: JSON escapes more than Sieve knows.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn list(texts: &[String]) -> String {
    let texts: Vec<_> = texts.iter().map(|t| quoted(t)).collect();
    format!("[{}]", texts.join(", "))
}

impl Script {
    fn parse(text: &str) -> Result<Self, Error> {
        let mut script = Self::default();
        for line in text.lines() {
            if let Some(rule) = line.strip_prefix(RULE) {
                script
                    .rules
                    .push(serde_json::from_str(rule).map_err(failed)?);
            } else if let Some(name) = line.strip_prefix(INCLUDES) {
                script.includes = Some(serde_json::from_str(name).map_err(failed)?);
            }
        }
        Ok(script)
    }

    fn write(&self) -> String {
        let mut needs = vec!["fileinto", "imap4flags", "mailboxid"];
        needs.extend(self.includes.as_ref().map(|_| "include"));
        let needs: Vec<_> = needs.into_iter().map(str::to_owned).collect();
        let mut text = format!(
            "# Written by Dockpost, which replaces it when its rules change.\nrequire {};\n",
            list(&needs)
        );
        for rule in &self.rules {
            let kept = serde_json::to_string(rule).expect("rules always serialize");
            text += &format!("\n{RULE}{kept}\n");
            if !rule.enabled {
                continue;
            }
            let tests: Vec<_> = [
                (r#"["from"]"#, &rule.from),
                (r#"["to", "cc"]"#, &rule.to),
                (r#"["subject"]"#, &rule.subject),
            ]
            .into_iter()
            .filter(|(_, texts)| !texts.is_empty())
            .map(|(headers, texts)| format!("header :contains {headers} {}", list(texts)))
            .collect();
            text += &format!("if allof({}) {{\n", tests.join(", "));
            if rule.mark_seen {
                text += "    addflag \"\\\\Seen\";\n";
            }
            if let Some(mailbox) = &rule.move_to {
                // Into the inbox once the folder is gone.
                text += &format!("    fileinto :mailboxid {} \"INBOX\";\n", quoted(mailbox));
            }
            text += "    stop;\n}\n";
        }
        if let Some(name) = &self.includes {
            let kept = serde_json::to_string(name).expect("strings always serialize");
            text += &format!("\n{INCLUDES}{kept}\ninclude :personal {};\n", quoted(name));
        }
        text
    }
}

/// An account's scripts on its server.
struct Scripts {
    session: dockpost_jmap::Session,
    account: String,
    stored: Vec<Stored>,
    script: Script,
}

impl Scripts {
    fn load(account: &Account) -> Result<Self, Error> {
        let session = session(account)?;
        let get = json!({ "accountId": account.remote_id });
        let answer = methods(&session, &[SIEVE], &[("SieveScript/get", get)]);
        let answer = answer.map_err(|error| match error {
            // What a server without Sieve says to it.
            Error::Failed(reason) if reason.contains("unknownCapability") => {
                Error::Failed("this mail server has no rules (Sieve)".to_owned())
            }
            error => error,
        })?;
        let stored: Vec<Stored> =
            serde_json::from_value(answer[0]["list"].clone()).map_err(failed)?;
        let mut loaded = Self {
            session,
            account: account.remote_id.clone(),
            stored,
            script: Script::default(),
        };
        if let Some(own) = loaded.own() {
            let text = download(&loaded.session, &loaded.account, &own.blob_id)?;
            let active = own.is_active;
            loaded.script = Script::parse(&text)?;
            if !active {
                // Another program took over: none of these runs.
                for rule in &mut loaded.script.rules {
                    rule.enabled = false;
                }
            }
        }
        let named = |name: &String| loaded.stored.iter().any(|s| s.name.as_ref() == Some(name));
        loaded.script.includes = (loaded.stored.iter())
            .find(|s| s.is_active && s.name.as_deref() != Some(NAME))
            .and_then(|s| s.name.clone())
            .or(loaded.script.includes.take().filter(named));
        Ok(loaded)
    }

    fn own(&self) -> Option<&Stored> {
        self.stored.iter().find(|s| s.name.as_deref() == Some(NAME))
    }

    fn save(&self) -> Result<(), Error> {
        let own = self.own();
        if self.script.rules.is_empty() {
            return own.map_or(Ok(()), |own| self.withdraw(own));
        }
        let url = (self.session.upload_url).replace("{accountId}", &percent_encode(&self.account));
        let headers = vec![("content-type".to_owned(), "application/sieve".to_owned())];
        let uploaded = send_with(
            crate::http::Method::Post,
            &url,
            headers,
            Some(self.script.write()),
        )?;
        let uploaded: Value = serde_json::from_str(&uploaded).map_err(failed)?;
        let blob = &uploaded["blobId"];
        let set = match own {
            Some(own) => json!({
                "accountId": self.account,
                "update": { &own.id: { "blobId": blob } },
                "onSuccessActivateScript": own.id,
            }),
            None => json!({
                "accountId": self.account,
                "create": { "own": { "name": NAME, "blobId": blob } },
                "onSuccessActivateScript": "#own",
            }),
        };
        methods(&self.session, &[SIEVE], &[("SieveScript/set", set)]).map(drop)
    }

    /// Removes Dockpost's script and gives way to the one that was active before.
    fn withdraw(&self, own: &Stored) -> Result<(), Error> {
        let before = self.script.includes.as_ref();
        let before = before.and_then(|n| self.stored.iter().find(|s| s.name.as_ref() == Some(n)));
        let mut calls = Vec::new();
        if own.is_active {
            // An active script cannot be destroyed.
            calls.push(match before {
                Some(before) => {
                    json!({ "accountId": self.account, "onSuccessActivateScript": before.id })
                }
                None => json!({ "accountId": self.account, "onSuccessDeactivateScript": true }),
            });
        }
        calls.push(json!({ "accountId": self.account, "destroy": [own.id] }));
        let calls: Vec<_> = calls.into_iter().map(|c| ("SieveScript/set", c)).collect();
        methods(&self.session, &[SIEVE], &calls).map(drop)
    }
}

impl Guest for Jmap {
    fn all(account: Account) -> Result<Rules, Error> {
        let script = Scripts::load(&account)?.script;
        let rule = |kept: Kept| Rule {
            id: kept.id.to_string(),
            enabled: kept.enabled,
            from: kept.from,
            to: kept.to,
            subject: kept.subject,
            move_to: kept.move_to,
            mark_seen: kept.mark_seen,
        };
        Ok(Rules {
            others: script.includes.is_some(),
            rules: script.rules.into_iter().map(rule).collect(),
        })
    }

    fn save(account: Account, rule: Rule) -> Result<(), Error> {
        let mut scripts = Scripts::load(&account)?;
        let rules = &mut scripts.script.rules;
        let kept = Kept {
            id: if rule.id.is_empty() {
                rules.iter().map(|r| r.id).max().unwrap_or(0) + 1
            } else {
                rule.id.parse().map_err(|_| gone())?
            },
            enabled: rule.enabled,
            from: rule.from,
            to: rule.to,
            subject: rule.subject,
            move_to: rule.move_to,
            mark_seen: rule.mark_seen,
        };
        if rule.id.is_empty() {
            rules.push(kept);
        } else {
            let place = rules.iter().position(|r| r.id == kept.id);
            rules[place.ok_or_else(gone)?] = kept;
        }
        scripts.save()
    }

    fn remove(account: Account, id: String) -> Result<(), Error> {
        let mut scripts = Scripts::load(&account)?;
        let before = scripts.script.rules.len();
        scripts.script.rules.retain(|r| r.id.to_string() != id);
        if scripts.script.rules.len() == before {
            return Ok(());
        }
        scripts.save()
    }
}

fn gone() -> Error {
    Error::Failed("the rule is no longer there".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_reads_back_as_it_was_and_escapes_what_it_looks_for() {
        let rule = Kept {
            id: 3,
            enabled: true,
            from: vec!["news@example.com".to_owned()],
            to: Vec::new(),
            subject: vec!["a \"b\" \\ c\"] { discard; }".to_owned()],
            move_to: Some("m1".to_owned()),
            mark_seen: true,
        };
        let script = Script {
            rules: vec![
                rule.clone(),
                Kept {
                    id: 4,
                    enabled: false,
                    ..rule
                },
            ],
            includes: Some("my \"own\"".to_owned()),
        };

        let text = script.write();

        assert_eq!(Script::parse(&text).unwrap(), script);
        assert_eq!(text.matches("\nif allof").count(), 1, "{text}");
        let code = "if allof(header :contains [\"from\"] [\"news@example.com\"], \
                    header :contains [\"subject\"] [\"a \\\"b\\\" \\\\ c\\\"] { discard; }\"]) {\n    \
                    addflag \"\\\\Seen\";\n    fileinto :mailboxid \"m1\" \"INBOX\";\n    stop;\n}\n";
        assert!(text.contains(code), "{text}");
        assert!(
            text.ends_with("include :personal \"my \\\"own\\\"\";\n"),
            "{text}"
        );
    }
}
