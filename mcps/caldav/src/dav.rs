//! The CalDAV conversation: find the calendars, ask for what is in them, and write objects back.
//!
//! CalDAV is WebDAV with two extra reports. Everything below is one of five requests:
//!
//! | request | what it asks |
//! |---|---|
//! | `PROPFIND` depth 0 | one property of one thing: who am I, where is my calendar home, what is this object's ETag |
//! | `PROPFIND` depth 1 | the calendars in the home |
//! | `REPORT calendar-query` | the events or tasks in a calendar, optionally in a time window |
//! | `PUT` | create or replace one object |
//! | `DELETE` | remove one object |
//!
//! Discovery happens once and is remembered, because it is three round trips before the first useful
//! answer and the result does not move. It is remembered in memory only: a daemon that restarts
//! discovers again, which costs one page load and cannot go stale.
//!
//! A calendar URL arrives in a tool argument, so it is shaped by whatever the model has read - an
//! event description, a mail body. It could name any host. It never reaches the network unchecked:
//! a request goes only to a server this account has a [`net::http::Client`] for, so the password
//! cannot be steered to a server of an author's choosing. There is one client for the configured
//! server, and one more for each server that server itself named during discovery, over https, in a
//! redirect or as the calendar home. iCloud keeps the calendars on a different host from the
//! principal, and the server's own word, given over TLS, is what every CalDAV client trusts there. The
//! same goes for a UID, which becomes a path segment; see [`safe_uid`].

use net::Stamp;
use net::http::{Client, Response, Url};

use crate::xml::{self, Node};

/// One calendar in the account.
pub struct Calendar {
    pub url: Url,
    pub name: String,
    /// `VEVENT`, `VTODO`, or both. A calendar that holds neither is not offered.
    pub components: Vec<String>,
    pub color: Option<String>,
}

/// One object in a calendar: an event or a task, as the server stores it.
pub struct Object {
    /// Where the server says this object is. It is normally `<calendar>/<uid>.ics`, and a write goes
    /// back to this href rather than to one built from the UID, because a server that files it
    /// somewhere else is entitled to.
    pub href: String,
    pub etag: Option<String>,
    /// The iCalendar text. [`crate::ical::parse`] reads it.
    pub data: String,
}

/// What must be true of what is already at an href for a write to go ahead.
pub enum Only {
    /// Nothing may be there. Creating an object, so a UID that already exists is refused rather than
    /// silently overwritten.
    IfAbsent,
    /// The object there must still have this ETag. Updating one, so a change somebody else made
    /// between the read and the write is refused rather than lost.
    IfUnchanged(String),
    /// Whatever is there is replaced.
    Whatever,
}

/// A connection to one CalDAV account.
pub struct Dav {
    /// One client per server this account reaches: the configured one first, then any the server
    /// named during discovery. See [`Dav::admit`].
    clients: Vec<Client>,
    base: Url,
    /// The calendar home, once discovery has found it.
    home: Option<Url>,
}

/// Where servers put the collection that answers `current-user-principal`, when the base URL does not.
///
/// The first is the standard's own answer and the rest are what particular servers do: `/dav.php` is
/// sabre/dav and Baikal, `/remote.php/dav` is Nextcloud, `/caldav` is Radicale and several others.
const ROOTS: &[&str] = &[
    "/.well-known/caldav",
    "/",
    "/dav",
    "/dav.php",
    "/caldav",
    "/remote.php/dav",
];

impl Dav {
    /// A connection to the account `base` names.
    pub fn new(base: Url, user: &str, password: &str) -> Dav {
        Dav {
            clients: vec![Client::new(&base, user, password)],
            base,
            home: None,
        }
    }

    /// Let a request reach the server `url` names, because the configured server named it.
    ///
    /// The configured server already has a client. Another is admitted only over https on both sides:
    /// the word that named it then came over TLS, and the password will go over TLS. A server that
    /// names a plain-http host for its calendars is refused, and the message says why.
    fn admit(&mut self, url: &Url) -> Result<(), String> {
        if self.clients.iter().any(|client| client.serves(url)) {
            return Ok(());
        }
        if self.base.scheme != "https" || url.scheme != "https" {
            return Err(format!(
                "{} named {} as the place to go next, and a password follows the server's word only \
                 over https",
                self.base.origin(),
                url.origin()
            ));
        }
        self.clients.push(self.clients[0].at(url));
        Ok(())
    }

    /// Where this account's calendars live, discovering it the first time it is asked for.
    pub fn home(&mut self) -> Result<Url, String> {
        if let Some(home) = &self.home {
            return Ok(home.clone());
        }

        let principal = self.principal()?;
        let answer = self.propfind(
            &principal,
            "0",
            "<d:propfind xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
             <d:prop><c:calendar-home-set/></d:prop></d:propfind>",
        )?;
        let href = href_in(&answer, "calendar-home-set").ok_or_else(|| {
            format!(
                "{} answered as a principal but named no calendar home, so there is nowhere to look \
                 for calendars.",
                principal.text()
            )
        })?;

        let home = principal.join(&href)?;
        self.admit(&home)?;
        self.home = Some(home.clone());
        Ok(home)
    }

    /// Who the password says we are. This is also the first request that proves the password works, so
    /// a wrong one is reported here and named as such.
    fn principal(&mut self) -> Result<Url, String> {
        const ASK: &str = "<d:propfind xmlns:d=\"DAV:\"><d:prop><d:current-user-principal/></d:prop></d:propfind>";

        // The base URL first: on a server set up for it, that is one round trip and the search below
        // never runs. A redirect is put in front of the remaining guesses, because the server has just
        // said where to look.
        let mut refused = false;
        let mut tried: Vec<Url> = Vec::new();
        let mut queue = vec![self.base.clone()];
        for root in ROOTS {
            queue.push(self.base.join(root)?);
        }
        while !queue.is_empty() {
            let url = queue.remove(0);
            if tried.contains(&url) {
                continue;
            }
            tried.push(url.clone());

            match self.request("PROPFIND", &url, &[("Depth", "0")], Some(ASK)) {
                Ok(response) if response.status == 401 || response.status == 403 => refused = true,
                Ok(response) if response.ok() || response.status == 207 => {
                    if let Ok(parsed) = xml::parse(&response.text())
                        && let Some(href) = href_in(&parsed, "current-user-principal")
                    {
                        let principal = url.join(&href)?;
                        self.admit(&principal)?;
                        return Ok(principal);
                    }
                }
                Ok(response) if matches!(response.status, 301 | 302 | 307 | 308) => {
                    // A redirect this account may not follow is one more path that answered nothing.
                    if let Some(location) = response.header("location")
                        && let Ok(next) = url.join(location)
                        && self.admit(&next).is_ok()
                    {
                        queue.insert(0, next);
                    }
                }
                // A path that is not there, or a server that answers something else, is not a failure:
                // it is one candidate out of six. A transport error is, and it stops the search,
                // because trying five more paths against a host that is down only wastes the timeout.
                Ok(_) => {}
                Err(e) => return Err(e),
            }
        }

        if refused {
            return Err(format!(
                "{} rejected the password. Check the user name and the password on the admin page.",
                self.base.origin()
            ));
        }
        Err(format!(
            "{} answered, but none of {} names a CalDAV principal. Check the server URL: it should be \
             the address of the CalDAV service, not of the web interface.",
            self.base.origin(),
            tried
                .iter()
                .map(|url| url.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    /// Every calendar in the account that holds events or tasks.
    pub fn calendars(&mut self) -> Result<Vec<Calendar>, String> {
        let home = self.home()?;
        let answer = self.propfind(
            &home,
            "1",
            "<d:propfind xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\" \
             xmlns:a=\"http://apple.com/ns/ical/\"><d:prop>\
             <d:resourcetype/><d:displayname/><c:supported-calendar-component-set/>\
             <a:calendar-color/></d:prop></d:propfind>",
        )?;

        let mut calendars = Vec::new();
        for response in answer.all("response") {
            let Some(href) = response.text_of("href") else {
                continue;
            };
            let Some(prop) = first_good_prop(response) else {
                continue;
            };
            // The home itself comes back in a depth-1 listing, and so does anything in it that is not
            // a calendar. `resourcetype` is what tells them apart.
            if prop
                .find("resourcetype")
                .and_then(|kind| kind.find("calendar"))
                .is_none()
            {
                continue;
            }

            let components: Vec<String> = prop
                .find("supported-calendar-component-set")
                .into_iter()
                .flat_map(|set| set.all("comp"))
                .filter_map(|comp| comp.attribute("name"))
                .map(str::to_ascii_uppercase)
                .collect();
            // A server that does not say what a calendar holds is taken to hold both, which is what
            // RFC 4791 says the absence means.
            let components = if components.is_empty() {
                vec!["VEVENT".to_owned(), "VTODO".to_owned()]
            } else {
                components
            };
            if !components.iter().any(|c| c == "VEVENT" || c == "VTODO") {
                continue;
            }

            let url = home.join(href)?;
            calendars.push(Calendar {
                name: prop
                    .text_of("displayname")
                    .map(str::to_owned)
                    // A calendar with no display name is shown by the last part of its path, which is
                    // what it is called on the server and better than an empty row in a list.
                    .unwrap_or_else(|| {
                        url.path
                            .trim_matches('/')
                            .rsplit('/')
                            .next()
                            .unwrap_or("calendar")
                            .to_owned()
                    }),
                components,
                color: prop.text_of("calendar-color").map(str::to_owned),
                url,
            });
        }
        Ok(calendars)
    }

    /// The objects of one kind in a calendar. `window` limits it to a time range, which the server
    /// applies, so a year of history never crosses the network to be filtered here.
    pub fn objects(
        &mut self,
        calendar: &Url,
        component: &str,
        window: Option<(Stamp, Stamp)>,
    ) -> Result<Vec<Object>, String> {
        let filter = match window {
            Some((from, to)) => format!(
                "<c:comp-filter name=\"{component}\">\
                 <c:time-range start=\"{}\" end=\"{}\"/></c:comp-filter>",
                from.ical(),
                to.ical()
            ),
            None => format!("<c:comp-filter name=\"{component}\"/>"),
        };
        let body = format!(
            "<c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
             <d:prop><d:getetag/><c:calendar-data/></d:prop>\
             <c:filter><c:comp-filter name=\"VCALENDAR\">{filter}</c:comp-filter></c:filter>\
             </c:calendar-query>"
        );

        let answer = self.report(calendar, &body)?;
        Ok(objects_in(&answer))
    }

    /// The objects whose UID contains `uid`, wherever in the calendar they are filed.
    ///
    /// `<calendar>/<uid>.ics` is a guess, and a server is free to file an object anywhere in the
    /// collection. Asking the server which href holds a UID is the only way to be sure, and it is the
    /// standard `calendar-query` filter, so every CalDAV server answers it. The filter is a substring
    /// match, which is what RFC 4791 defines `text-match` as, so the caller checks the UID exactly
    /// before it acts on an object: `a1` would otherwise find every object with `a1` in its UID.
    pub fn by_uid(
        &mut self,
        calendar: &Url,
        component: &str,
        uid: &str,
    ) -> Result<Vec<Object>, String> {
        let body = format!(
            "<c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
             <d:prop><d:getetag/><c:calendar-data/></d:prop>\
             <c:filter><c:comp-filter name=\"VCALENDAR\">\
             <c:comp-filter name=\"{component}\">\
             <c:prop-filter name=\"UID\">\
             <c:text-match collation=\"i;octet\">{}</c:text-match>\
             </c:prop-filter></c:comp-filter></c:comp-filter></c:filter>\
             </c:calendar-query>",
            xml::escape(uid)
        );
        let answer = self.report(calendar, &body)?;
        Ok(objects_in(&answer))
    }

    /// Create or replace one object.
    pub fn put(&mut self, href: &Url, ics: &str, only: Only) -> Result<(), String> {
        let condition = match &only {
            Only::IfAbsent => vec![("If-None-Match", "*")],
            Only::IfUnchanged(etag) => vec![("If-Match", etag.as_str())],
            Only::Whatever => vec![],
        };
        let mut headers = vec![("Content-Type", "text/calendar; charset=utf-8")];
        headers.extend(condition);

        let response = self.request("PUT", href, &headers, Some(ics))?;
        match response.status {
            200 | 201 | 204 => Ok(()),
            412 => Err(match only {
                Only::IfAbsent => "something with that identifier is already in this calendar".to_owned(),
                _ => "somebody else changed this since it was read; read it again and re-apply the change"
                    .to_owned(),
            }),
            _ => Err(failed("write to", href, &response)),
        }
    }

    /// Remove one object. `etag` refuses the delete if it has changed since it was read.
    pub fn delete(&mut self, href: &Url, etag: Option<&str>) -> Result<(), String> {
        let headers: Vec<(&str, &str)> = match etag {
            Some(etag) => vec![("If-Match", etag)],
            None => vec![],
        };
        let response = self.request("DELETE", href, &headers, None)?;
        match response.status {
            200 | 202 | 204 => Ok(()),
            404 => Err("there is nothing there to delete".to_owned()),
            412 => Err("somebody else changed this since it was read; read it again".to_owned()),
            _ => Err(failed("delete", href, &response)),
        }
    }

    fn propfind(&mut self, url: &Url, depth: &str, body: &str) -> Result<Node, String> {
        let response = self.request("PROPFIND", url, &[("Depth", depth)], Some(body))?;
        if response.status != 207 && !response.ok() {
            return Err(failed("read", url, &response));
        }
        xml::parse(&response.text())
            .map_err(|e| format!("{} answered PROPFIND with {e}", url.text()))
    }

    fn report(&mut self, url: &Url, body: &str) -> Result<Node, String> {
        let response = self.request("REPORT", url, &[("Depth", "1")], Some(body))?;
        if response.status != 207 && !response.ok() {
            return Err(failed("read", url, &response));
        }
        xml::parse(&response.text()).map_err(|e| format!("{} answered REPORT with {e}", url.text()))
    }

    fn request(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<Response, String> {
        // Every request here carries XML except a PUT, which says so itself. A header may appear once,
        // so the default is added only when the caller gave none.
        let mut all = headers.to_vec();
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        {
            all.push(("Content-Type", "application/xml; charset=utf-8"));
        }
        let client = self
            .clients
            .iter_mut()
            .find(|client| client.serves(url))
            .ok_or_else(|| {
                format!(
                    "refusing to send credentials to {}: this account is on {}",
                    url.origin(),
                    self.base.origin()
                )
            })?;
        Ok(client.request(method, url, &all, body)?)
    }
}

/// A short line saying what failed and what the server said about it.
fn failed(verb: &str, url: &Url, response: &Response) -> String {
    let said = response.text();
    let said = said.trim();
    // A server's error body is often a whole HTML page. The first line of it is usually the useful
    // part, and the rest would drown the message.
    let first = said
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let detail = if first.is_empty() {
        String::new()
    } else {
        format!(": {}", first.chars().take(200).collect::<String>())
    };
    format!(
        "cannot {verb} {} - the server answered {}{detail}",
        url.text(),
        response.status
    )
}

/// The `prop` of the first `propstat` that succeeded. A server answers one `propstat` per status, so a
/// property it does not have comes back under 404 beside the ones under 200.
fn first_good_prop(response: &Node) -> Option<&Node> {
    response
        .all("propstat")
        .find(|propstat| {
            propstat
                .text_of("status")
                // No status at all is taken as success: a few servers omit it when everything
                // succeeded, and refusing those would lose the whole listing.
                .is_none_or(|status| status.contains(" 200"))
        })
        .and_then(|propstat| propstat.find("prop"))
}

/// The href inside a named property, wherever the server nested it.
fn href_in(answer: &Node, property: &str) -> Option<String> {
    let mut properties = Vec::new();
    answer.descendants(property, &mut properties);
    for property in properties {
        let mut hrefs = Vec::new();
        property.descendants("href", &mut hrefs);
        if let Some(href) = hrefs
            .first()
            .map(|node| node.text.trim())
            .filter(|t| !t.is_empty())
        {
            return Some(href.to_owned());
        }
    }
    None
}

/// Every object in a multistatus answer. A response with no href names nothing a write could go back
/// to, and RFC 4918 requires one, so such a response is skipped.
fn objects_in(answer: &Node) -> Vec<Object> {
    answer
        .all("response")
        .filter_map(|response| {
            let prop = first_good_prop(response)?;
            let data = prop.text_of("calendar-data")?;
            let href = response.text_of("href")?.trim();
            if href.is_empty() {
                return None;
            }
            Some(Object {
                href: href.to_owned(),
                // An entity tag is opaque, quotes and `W/` included: it goes back to the server in
                // `If-Match` exactly as it came, or the server does not recognise its own tag.
                etag: prop.text_of("getetag").map(|etag| etag.trim().to_owned()),
                data: data.to_owned(),
            })
        })
        .collect()
}

/// Refuse a UID that could address something other than the object it names.
///
/// A UID becomes a path segment: the object at `<calendar>/<uid>.ics`. One with a slash in it would
/// address a different collection, and one with a `%` could be read as an escape by the server. UIDs
/// that servers actually mint - a UUID, or `something@host` - pass. The check is here rather than in
/// each caller because this is the one place a UID becomes a path.
pub fn safe_uid(uid: &str) -> Result<&str, String> {
    let ok = !uid.is_empty()
        && uid != "."
        && uid != ".."
        && uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@-".contains(&b));
    if ok {
        Ok(uid)
    } else {
        Err(format!(
            "`{uid}` is not a usable identifier: it may hold only letters, digits, and `.`, `_`, `@`, \
             `-`. One with a path separator in it would address something in another calendar."
        ))
    }
}

/// Where a new object goes: `<calendar>/<uid>.ics`, which is where almost every server files one.
///
/// Only a create uses it. An object that exists is found by [`Dav::by_uid`] and written back to the
/// href the server reports, because a server may keep an object anywhere in the collection.
pub fn object_url(calendar: &Url, uid: &str) -> Result<Url, String> {
    let uid = safe_uid(uid)?;
    let path = calendar.path.trim_end_matches('/');
    Ok(Url {
        path: format!("{path}/{uid}.ics"),
        ..calendar.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uid_that_could_address_another_collection_is_refused() {
        for hostile in ["../other/thing", "a/b", "", ".", "..", "a%2fb", "a b"] {
            assert!(safe_uid(hostile).is_err(), "{hostile} passed");
        }
        for real in [
            "550e8400-e29b-41d4-a716-446655440000",
            "event@example.org",
            "abc_123.4",
        ] {
            assert!(safe_uid(real).is_ok(), "{real} was refused");
        }
    }

    #[test]
    fn an_object_url_is_the_calendar_plus_the_uid() {
        let calendar = Url::parse("https://dav.example.org/dav/me/personal/").expect("a calendar");
        assert_eq!(
            object_url(&calendar, "abc-123").expect("a url").text(),
            "https://dav.example.org/dav/me/personal/abc-123.ics"
        );
        // A calendar URL with no trailing slash gives the same answer.
        let bare = Url::parse("https://dav.example.org/dav/me/personal").expect("a calendar");
        assert_eq!(
            object_url(&bare, "abc-123").expect("a url").path,
            "/dav/me/personal/abc-123.ics"
        );
    }

    /// A property the server does not have comes back under 404 beside the ones under 200. Reading the
    /// wrong `propstat` is how a calendar loses its name.
    #[test]
    fn the_failed_half_of_a_response_is_not_read() {
        let answer = xml::parse(
            "<multistatus><response><href>/c/</href>\
             <propstat><prop><getctag/></prop><status>HTTP/1.1 404 Not Found</status></propstat>\
             <propstat><prop><displayname>Work</displayname></prop><status>HTTP/1.1 200 OK</status></propstat>\
             </response></multistatus>",
        )
        .expect("a multistatus");
        let response = answer.find("response").expect("a response");
        let prop = first_good_prop(response).expect("the good half");
        assert_eq!(prop.text_of("displayname"), Some("Work"));
    }

    #[test]
    fn a_principal_href_is_found_however_the_server_nests_it() {
        let answer = xml::parse(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:propstat><d:prop>\
             <d:current-user-principal><d:href>/p/me/</d:href></d:current-user-principal>\
             </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
        )
        .expect("a multistatus");
        assert_eq!(
            href_in(&answer, "current-user-principal").as_deref(),
            Some("/p/me/")
        );
        assert_eq!(href_in(&answer, "calendar-home-set"), None);
    }

    #[test]
    /// RFC 7232 makes `If-Match` a quoted entity-tag, and sabre/dav and Radicale compare the header
    /// to their quoted tag byte for byte. Stripping the quotes once made every conditional update
    /// answer 412.
    fn an_etag_keeps_its_quotes_and_its_weak_marker() {
        let answer = xml::parse(
            "<multistatus><response><href>/c/x.ics</href><propstat><prop>\
             <getetag>W/&quot;abc123&quot;</getetag>\
             <calendar-data>BEGIN:VCALENDAR\nEND:VCALENDAR</calendar-data>\
             </prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>",
        )
        .expect("a multistatus");
        let objects = objects_in(&answer);
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].etag.as_deref(), Some("W/\"abc123\""));
        assert_eq!(objects[0].href, "/c/x.ics");
    }

    /// A response with no calendar data in it is not an object. Some servers list the collection
    /// itself in a report answer.
    #[test]
    fn a_response_without_calendar_data_is_not_an_object() {
        let answer = xml::parse(
            "<multistatus><response><href>/c/</href><propstat><prop><getetag>\"x\"</getetag></prop>\
             <status>HTTP/1.1 200 OK</status></propstat></response></multistatus>",
        )
        .expect("a multistatus");
        assert!(objects_in(&answer).is_empty());
    }
}
