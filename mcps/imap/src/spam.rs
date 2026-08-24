//! Deciding whether a message looks like spam, from its sender's domain and its headers.
//!
//! Everything here is deterministic: no network lookup, no model, no score that drifts. A rule either
//! matches or it does not, and each match says which rule it was, so a person reading the answer can
//! disagree with it. That is the point of doing it this way. A tool that says "this is spam, trust me"
//! is one you cannot audit, and mail is the wrong place for that.
//!
//! Two kinds of check. The domain check knows throwaway providers and a few shapes that only phishing
//! domains have. The header check reads what the sending software and the receiving server already
//! recorded: which bulk mailer sent it, whether SPF and DMARC passed, and whether the unsubscribe link
//! and the reply address belong to the sender at all. The second kind catches a fresh domain that no
//! list has yet, which is most of what gets through.
//!
//! None of it deletes anything on its own. The tools that sweep are on the admin door and preview by
//! default.

use std::collections::BTreeSet;

/// Throwaway and disposable mail providers: an address at one of these is meant to last an hour.
///
/// Privacy relays a real correspondent might use - Apple's Hide My Email, DuckDuckGo, Firefox Relay,
/// SimpleLogin, AnonAddy - are deliberately not here. They forward mail from people who mean it, and a
/// sweep that deleted them would throw away real correspondence.
const THROWAWAY: &[&str] = &[
    "10minutemail.com",
    "10minutemail.net",
    "dispostable.com",
    "discard.email",
    "discardmail.com",
    "emailondeck.com",
    "fakeinbox.com",
    "getnada.com",
    "grr.la",
    "guerrillamail.com",
    "guerrillamail.net",
    "guerrillamail.org",
    "jetable.org",
    "mailcatch.com",
    "maildrop.cc",
    "mailinator.com",
    "mailnesia.com",
    "minutemail.com",
    "mohmal.com",
    "mytrashmail.com",
    "nada.email",
    "sharklasers.com",
    "spam4.me",
    "spambox.us",
    "spamgourmet.com",
    "tempail.com",
    "tempmail.com",
    "temp-mail.org",
    "tempr.email",
    "throwaway.email",
    "throwawaymail.com",
    "tmpmail.net",
    "tmpmail.org",
    "trashmail.com",
    "trashmail.net",
    "trashmail.org",
    "yopmail.com",
    "yopmail.fr",
    "yopmail.net",
];

/// Domains reserved by standards for documentation and testing. Real mail never comes from one.
const RESERVED: &[&str] = &[
    "example.com",
    "example.net",
    "example.org",
    "test.com",
    "invalid",
];

/// Substrings that name mass-mailing software in `X-Mailer` or `User-Agent`.
///
/// Every one of these is legal and some are used by people sending a newsletter you asked for, so a
/// match is an indicator and never a verdict.
const BULK_MAILERS: &[&str] = &[
    "acelle",
    "advanced mass sender",
    "atomic mail sender",
    "bulk mailer",
    "easymail",
    "gammadyne",
    "mass mailer",
    "mumara",
    "phplist",
    "phpmailer",
    "powermta",
    "sendblaster",
    "sendy",
    "turbo-mailer",
    "x-bulkmailer",
];

/// How sure a rule is about what it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn name(self) -> &'static str {
        match self {
            Confidence::Low => "low",
            Confidence::Medium => "medium",
            Confidence::High => "high",
        }
    }

    /// Read a confidence a caller named. Anything else is an error rather than a silent default,
    /// because this is the threshold a delete runs at.
    pub fn parse(name: &str) -> Result<Confidence, String> {
        match name.to_ascii_lowercase().as_str() {
            "low" => Ok(Confidence::Low),
            "medium" => Ok(Confidence::Medium),
            "high" => Ok(Confidence::High),
            other => Err(format!(
                "`{other}` is not a confidence; use low, medium, or high"
            )),
        }
    }
}

/// One thing a rule noticed.
#[derive(Debug, Clone)]
pub struct Flag {
    /// Where it was found: a header name, or `sender` for the domain checks.
    pub source: String,
    pub reason: String,
    pub confidence: Confidence,
}

/// The lists a person keeps: domains always treated as spam, and domains never treated as spam.
#[derive(Debug, Clone, Default)]
pub struct Lists {
    pub spam: BTreeSet<String>,
    pub allowed: BTreeSet<String>,
}

/// The domain of an address, lowercased. `None` when there is no address in the text.
pub fn domain_of(address: &str) -> Option<String> {
    let bare = crate::mail::bare_address(address);
    let domain = bare.rsplit_once('@')?.1.trim();
    // A trailing dot is a fully qualified name and means the same domain.
    let domain = domain.trim_end_matches('.');
    (!domain.is_empty() && domain.contains('.')).then(|| domain.to_owned())
}

impl Lists {
    /// Whether the allow list covers this sender. It wins over every other check, which is what makes
    /// it useful: a domain on it can be as odd-looking as it likes and fail whatever header check it
    /// fails, and no sweep touches its mail.
    pub fn allows(&self, address: &str) -> bool {
        domain_of(address)
            .is_some_and(|domain| self.allowed.iter().any(|allowed| related(&domain, allowed)))
    }
}

/// Judge one sender's address. An allowed sender is never flagged.
pub fn check_sender(address: &str, lists: &Lists) -> Option<Flag> {
    if lists.allows(address) {
        return None;
    }
    let domain = domain_of(address)?;
    if lists.spam.contains(&domain) {
        return Some(Flag {
            source: "sender".to_owned(),
            reason: format!("`{domain}` is on your spam list"),
            confidence: Confidence::High,
        });
    }
    if THROWAWAY.contains(&domain.as_str()) {
        return Some(Flag {
            source: "sender".to_owned(),
            reason: format!("`{domain}` is a throwaway mail provider"),
            confidence: Confidence::High,
        });
    }
    if RESERVED.contains(&domain.as_str()) {
        return Some(Flag {
            source: "sender".to_owned(),
            reason: format!(
                "`{domain}` is reserved for documentation, so no real mail comes from it"
            ),
            confidence: Confidence::High,
        });
    }
    suspicious_shape(&domain).map(|reason| Flag {
        source: "sender".to_owned(),
        reason,
        confidence: Confidence::Medium,
    })
}

/// The domain shapes that phishing uses and ordinary domains do not.
fn suspicious_shape(domain: &str) -> Option<String> {
    let name = domain.split('.').next().unwrap_or(domain);

    // A punycode domain spells a name in another script. That is a legitimate feature, and it is also
    // how `xn--pple-43d.com` is made to look like `apple.com`.
    if domain.starts_with("xn--") || domain.contains(".xn--") {
        return Some(format!(
            "`{domain}` is a punycode name, which can be made to look like a different one"
        ));
    }
    // Twenty or more characters of nothing but letters and digits is a generated domain.
    if name.len() >= 20 && name.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(format!(
            "`{domain}` looks generated: {} characters with no structure",
            name.len()
        ));
    }
    // Five digits in a row is a serial number, not a name somebody chose.
    if longest_digit_run(domain) >= 5 {
        return Some(format!("`{domain}` holds a long run of digits"));
    }
    // A word that belongs on a bank's login page, with a number after it.
    const ALARMING: &[&str] = &[
        "secure", "verify", "login", "account", "update", "confirm", "suspend", "signin", "billing",
    ];
    if let Some(word) = ALARMING.iter().find(|word| name.contains(*word))
        && name.chars().any(|c| c.is_ascii_digit())
    {
        return Some(format!(
            "`{domain}` pairs `{word}` with a number, which is a phishing shape"
        ));
    }
    None
}

fn longest_digit_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c.is_ascii_digit() { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}

/// Judge a message by what its headers already record.
///
/// `from` is the message's own `From` value, needed for the two checks that compare a domain against
/// the sender's.
pub fn check_headers(headers: &crate::mime::Headers, from: &str) -> Vec<Flag> {
    let mut flags = Vec::new();
    let value = |name: &str| {
        headers
            .get(name)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };

    // The software that sent it.
    if let Some((header, mailer)) = value("x-mailer")
        .map(|v| ("X-Mailer", v))
        .or_else(|| value("user-agent").map(|v| ("User-Agent", v)))
    {
        let lower = mailer.to_ascii_lowercase();
        if let Some(hit) = BULK_MAILERS
            .iter()
            .find(|signature| lower.contains(*signature))
        {
            flags.push(Flag {
                source: header.to_owned(),
                reason: format!("sent by a mass-mailing tool ({hit})"),
                confidence: Confidence::Medium,
            });
        }
    }

    // A mass-mail marker, or a claim to be a mailing list without any of a mailing list's headers.
    if let Some(precedence) = value("precedence") {
        let marker = precedence.to_ascii_lowercase();
        if marker == "bulk" || marker == "junk" {
            flags.push(Flag {
                source: "Precedence".to_owned(),
                reason: format!("marked `{marker}`, which is a mass-mail marker"),
                confidence: Confidence::Low,
            });
        } else if marker == "list"
            && value("list-id").is_none()
            && value("list-unsubscribe").is_none()
        {
            flags.push(Flag {
                source: "Precedence".to_owned(),
                reason: "claims to be a mailing list but carries no mailing-list headers"
                    .to_owned(),
                confidence: Confidence::Low,
            });
        }
    }

    // What the receiving server made of the sender's authentication. This is the strongest signal
    // available without a lookup, because the check already happened and the answer is recorded.
    if let Some(results) = value("authentication-results") {
        let lower = results.to_ascii_lowercase();
        for (method, outcome, reason, confidence) in [
            (
                "dmarc=",
                "fail",
                "DMARC failed: the message is not from where it claims",
                Confidence::High,
            ),
            // Low, because the absence of a policy is not evidence of spam: many small and ordinary
            // senders publish none. It is context beside the other signals, never a reason to delete.
            (
                "dmarc=",
                "none",
                "no DMARC policy, so the sender cannot be checked",
                Confidence::Low,
            ),
            (
                "spf=",
                "fail",
                "SPF failed: this server was not allowed to send for that domain",
                Confidence::High,
            ),
            (
                "spf=",
                "softfail",
                "SPF softfail: this server was probably not allowed to send",
                Confidence::Medium,
            ),
            (
                "dkim=",
                "fail",
                "the DKIM signature did not verify",
                Confidence::Medium,
            ),
        ] {
            if lower.contains(&format!("{method}{outcome}")) {
                flags.push(Flag {
                    source: "Authentication-Results".to_owned(),
                    reason: reason.to_owned(),
                    confidence,
                });
            }
        }
    }

    let Some(from_domain) = domain_of(from) else {
        return flags;
    };

    // An unsubscribe link that goes somewhere unrelated to the sender.
    if let Some(unsubscribe) = value("list-unsubscribe") {
        let hosts = hosts_in(unsubscribe);
        if !hosts.is_empty() && !hosts.iter().any(|host| related(host, &from_domain)) {
            flags.push(Flag {
                source: "List-Unsubscribe".to_owned(),
                reason: format!(
                    "the unsubscribe link goes to {}, which is unrelated to {from_domain}",
                    hosts.join(", ")
                ),
                confidence: Confidence::Low,
            });
        }
    }

    // A reply address at a different domain: the shape of an invoice fraud.
    if let Some(reply_to) = value("reply-to")
        && let Some(reply_domain) = domain_of(reply_to)
        && !related(&reply_domain, &from_domain)
    {
        flags.push(Flag {
            source: "Reply-To".to_owned(),
            reason: format!("replies would go to {reply_domain}, not to {from_domain}"),
            confidence: Confidence::Low,
        });
    }

    flags
}

/// Whether two host names belong together: equal, or one below the other.
///
/// `mail.firma.de` and `firma.de` are related. This is deliberately simpler than a public-suffix
/// lookup, which would need a list that goes stale; the cost is that `a.co.uk` and `b.co.uk` are not
/// called related, which is the safe direction to be wrong in.
fn related(a: &str, b: &str) -> bool {
    let a = a.trim_start_matches('.').to_ascii_lowercase();
    let b = b.trim_start_matches('.').to_ascii_lowercase();
    a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
}

/// The host names in a header full of URLs and mail addresses.
fn hosts_in(value: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for piece in value.split(['<', '>', ',', ' ']) {
        let piece = piece.trim();
        if let Some(rest) = piece
            .strip_prefix("https://")
            .or_else(|| piece.strip_prefix("http://"))
        {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = host.rsplit_once(':').map_or(host, |(name, port)| {
                if port.chars().all(|c| c.is_ascii_digit()) {
                    name
                } else {
                    host
                }
            });
            if !host.is_empty() {
                hosts.push(host.to_ascii_lowercase());
            }
        } else if let Some(address) = piece.strip_prefix("mailto:")
            && let Some(domain) = domain_of(address)
        {
            hosts.push(domain);
        }
    }
    hosts.sort();
    hosts.dedup();
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime;

    fn lists() -> Lists {
        Lists::default()
    }

    #[test]
    fn a_throwaway_provider_is_recognised_and_a_real_one_is_not() {
        let flagged = check_sender("someone@mailinator.com", &lists()).expect("flagged");
        assert_eq!(flagged.confidence, Confidence::High);
        assert!(flagged.reason.contains("throwaway"), "{}", flagged.reason);

        assert!(check_sender("Ann <ann@firma.de>", &lists()).is_none());
        assert!(check_sender("no address at all", &lists()).is_none());
    }

    /// A privacy relay forwards mail from somebody who means it. Sweeping those away would lose real
    /// correspondence, so they are deliberately not on the list.
    #[test]
    fn a_privacy_relay_is_not_treated_as_a_throwaway() {
        for relay in [
            "a@duck.com",
            "b@relay.firefox.com",
            "c@simplelogin.co",
            "d@anonaddy.me",
            "e@privaterelay.appleid.com",
        ] {
            assert!(
                check_sender(relay, &lists()).is_none(),
                "{relay} was flagged"
            );
        }
    }

    #[test]
    fn the_domain_shapes_only_phishing_has() {
        let shapes = [
            ("a@xn--pple-43d.com", "punycode"),
            ("a@qkzwmvptrbxnlsdhcfgj.com", "generated"),
            ("a@mail1234567.net", "digits"),
            ("a@secure-login24.com", "phishing shape"),
        ];
        for (address, expected) in shapes {
            let flag = check_sender(address, &lists())
                .unwrap_or_else(|| panic!("{address} was not flagged"));
            assert_eq!(flag.confidence, Confidence::Medium);
            assert!(flag.reason.contains(expected), "{address}: {}", flag.reason);
        }
    }

    /// Ordinary domains that must not be caught by the shape rules.
    #[test]
    fn ordinary_domains_are_left_alone() {
        for good in [
            "a@firma.de",
            "a@mail.firma-und-partner.de",
            "a@1und1.de",
            "a@t-online.de",
            "a@news.bahn.de",
            "a@bank.example-institute.org",
        ] {
            assert!(check_sender(good, &lists()).is_none(), "{good} was flagged");
        }
    }

    /// The allow list wins over every other rule, which is what makes it worth having.
    #[test]
    fn the_allow_list_beats_every_other_rule() {
        let mut lists = Lists::default();
        lists.allowed.insert("mailinator.com".to_owned());
        assert!(check_sender("a@mailinator.com", &lists).is_none());

        // And it covers subdomains, so allowing a company covers its newsletter host.
        lists.allowed.insert("firma.de".to_owned());
        lists.spam.insert("news.firma.de".to_owned());
        assert!(check_sender("a@news.firma.de", &lists).is_none());
    }

    #[test]
    fn a_domain_on_the_spam_list_is_flagged_with_the_reason_being_the_list() {
        let mut lists = Lists::default();
        lists.spam.insert("newsletter.example-shop.de".to_owned());
        let flag = check_sender("a@newsletter.example-shop.de", &lists).expect("flagged");
        assert!(flag.reason.contains("your spam list"), "{}", flag.reason);
    }

    fn headers_of(raw: &str) -> mime::Headers {
        mime::parse(raw.as_bytes()).headers
    }

    #[test]
    fn a_failed_authentication_check_is_the_strongest_header_signal() {
        let headers = headers_of(
            "Authentication-Results: mx.example.org; spf=fail smtp.mailfrom=firma.de; dmarc=fail\r\n\r\n",
        );
        let flags = check_headers(&headers, "a@firma.de");
        assert_eq!(flags.len(), 2, "{flags:?}");
        assert!(
            flags.iter().all(|flag| flag.confidence == Confidence::High),
            "{flags:?}"
        );
    }

    #[test]
    fn a_passing_message_raises_nothing() {
        let headers = headers_of(
            "Authentication-Results: mx.example.org; spf=pass; dkim=pass; dmarc=pass\r\n\
             From: Ann <ann@firma.de>\r\nReply-To: Ann <ann@firma.de>\r\n\r\n",
        );
        assert!(check_headers(&headers, "Ann <ann@firma.de>").is_empty());
    }

    /// The shape of an invoice fraud: the reply goes somewhere else.
    #[test]
    fn a_reply_address_at_another_domain_is_noticed() {
        let headers = headers_of("Reply-To: buchhaltung@firma-de-zahlung.com\r\n\r\n");
        let flags = check_headers(&headers, "Buchhaltung <buchhaltung@firma.de>");
        assert_eq!(flags.len(), 1, "{flags:?}");
        assert!(
            flags[0].reason.contains("firma-de-zahlung.com"),
            "{}",
            flags[0].reason
        );

        // A reply to a subdomain of the sender is ordinary and must not be flagged.
        let same = headers_of("Reply-To: support@mail.firma.de\r\n\r\n");
        assert!(check_headers(&same, "a@firma.de").is_empty());
    }

    #[test]
    fn an_unsubscribe_link_at_an_unrelated_host_is_noticed() {
        let headers = headers_of(
            "List-Unsubscribe: <https://klick.tracker-99.com/u/abc>, <mailto:u@tracker-99.com>\r\n\r\n",
        );
        let flags = check_headers(&headers, "news@firma.de");
        assert_eq!(flags.len(), 1, "{flags:?}");
        assert!(
            flags[0].reason.contains("tracker-99.com"),
            "{}",
            flags[0].reason
        );

        // A newsletter whose unsubscribe link is on its own sending host is normal.
        let normal = headers_of("List-Unsubscribe: <https://mail.firma.de/u/abc>\r\n\r\n");
        assert!(check_headers(&normal, "news@firma.de").is_empty());
    }

    #[test]
    fn a_mass_mailing_tool_is_an_indicator_and_not_a_verdict() {
        let headers = headers_of("X-Mailer: PHPMailer 6.8.0\r\n\r\n");
        let flags = check_headers(&headers, "a@firma.de");
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].confidence, Confidence::Medium);
    }

    #[test]
    fn hosts_are_pulled_out_of_a_header_full_of_urls() {
        assert_eq!(
            hosts_in("<https://a.example.org:8443/u?x=1>, <mailto:leave@b.example.org>"),
            ["a.example.org", "b.example.org"]
        );
        assert!(hosts_in("nothing here").is_empty());
    }

    #[test]
    fn related_hosts_are_the_ones_below_each_other() {
        assert!(related("firma.de", "firma.de"));
        assert!(related("mail.firma.de", "firma.de"));
        assert!(related("firma.de", "mail.firma.de"));
        assert!(!related("firma.de", "firma-de.com"));
        assert!(!related("afirma.de", "firma.de"));
    }

    #[test]
    fn a_confidence_a_caller_named_wrongly_is_refused() {
        assert_eq!(Confidence::parse("HIGH"), Ok(Confidence::High));
        assert!(Confidence::parse("very").is_err());
    }
}
