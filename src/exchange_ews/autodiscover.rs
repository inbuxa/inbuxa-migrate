/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-FileCopyrightText: 2026 Coffey Labs LLC <legal@coffeylabs.org>
 *
 * SPDX-License-Identifier: Apache-2.0 OR MIT
 */

use quick_xml::NsReader;
use quick_xml::events::Event;
use serde_json::Value;
use ureq::Agent;
use ureq::config::Config;

use crate::exchange_ews::error::EwsError;
use crate::exchange_ews::parse::entity_to_char;
use crate::net::{CertOverride, tls, with_timeouts};

const V2_HOST: &str = "https://outlook.office365.com";
const POX_REQ_NS: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006";
const POX_RESP_NS: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a";

pub fn is_fully_qualified_ews_url(url: &str) -> bool {
    let parsed = match url::Url::parse(url) {
        Ok(u) => u,
        Err(_) => return false,
    };
    if parsed.scheme() != "https" {
        return false;
    }
    parsed.path().eq_ignore_ascii_case("/EWS/Exchange.asmx")
}

#[derive(Debug, Clone)]
pub struct DiscoveryResult {
    pub ews_url: String,
    pub source: DiscoverySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverySource {
    V2,
    V1,
    SuppliedUrl,
}

pub fn discover(
    supplied_url: Option<&str>,
    email: Option<&str>,
    auth_header: Option<&str>,
    certs: &CertOverride,
) -> Result<DiscoveryResult, EwsError> {
    if let Some(url) = supplied_url
        && is_fully_qualified_ews_url(url)
    {
        return Ok(DiscoveryResult {
            ews_url: url.to_owned(),
            source: DiscoverySource::SuppliedUrl,
        });
    }
    let Some(email) = email else {
        return Err(EwsError::AutodiscoverFailed(
            "either a fully-qualified --url or --mailbox is required".to_owned(),
        ));
    };
    // Autodiscover v2 is Microsoft's own service and is always verified; a v1
    // candidate gets the relaxed agent only if `--allow-invalid-certs` covers it.
    let strict = build_agent(false);
    let lax = certs.is_active().then(|| build_agent(true));
    let pick = |url: &str| -> &Agent {
        match &lax {
            Some(agent) if certs.allows(url) => agent,
            _ => &strict,
        }
    };
    if let Ok(url) = autodiscover_v2(&strict, email) {
        return Ok(DiscoveryResult {
            ews_url: url,
            source: DiscoverySource::V2,
        });
    }
    let mut tried: Vec<String> = Vec::new();
    let mut redirects: u8 = 0;
    let mut url_redirects: u8 = 0;
    let mut current_email = email.to_owned();
    'outer: loop {
        let domain = current_email
            .split('@')
            .nth(1)
            .ok_or_else(|| EwsError::AutodiscoverFailed("--mailbox is not an email".to_owned()))?;
        let candidates = pox_candidates(domain);
        for candidate in &candidates {
            tried.push(candidate.clone());
            match autodiscover_v1(pick(candidate), candidate, &current_email, auth_header) {
                Ok(PoxOutcome::EwsUrl(url)) => {
                    return Ok(DiscoveryResult {
                        ews_url: url,
                        source: DiscoverySource::V1,
                    });
                }
                Ok(PoxOutcome::RedirectAddr(addr)) => {
                    if redirects >= 4 {
                        return Err(EwsError::AutodiscoverLoop);
                    }
                    redirects += 1;
                    current_email = addr;
                    continue 'outer;
                }
                Ok(PoxOutcome::RedirectUrl(url)) => {
                    if url_redirects >= 1 {
                        return Err(EwsError::AutodiscoverLoop);
                    }
                    url_redirects += 1;
                    tried.push(url.clone());
                    if let Ok(PoxOutcome::EwsUrl(u)) =
                        autodiscover_v1(pick(&url), &url, &current_email, auth_header)
                    {
                        return Ok(DiscoveryResult {
                            ews_url: u,
                            source: DiscoverySource::V1,
                        });
                    }
                    continue;
                }
                Err(_) | Ok(PoxOutcome::Failed) => continue,
            }
        }
        break;
    }
    if let Some(url) = supplied_url {
        return Ok(DiscoveryResult {
            ews_url: url.to_owned(),
            source: DiscoverySource::SuppliedUrl,
        });
    }
    Err(EwsError::AutodiscoverFailed(format!(
        "tried {} candidate(s), none returned a v1 EwsUrl",
        tried.len()
    )))
}

fn build_agent(accept_invalid: bool) -> Agent {
    let config: Config = with_timeouts!(
        Config::builder()
            .http_status_as_error(false)
            .tls_config(tls(accept_invalid))
    )
    .build();
    config.new_agent()
}

fn autodiscover_v2(agent: &Agent, email: &str) -> Result<String, EwsError> {
    let url = format!(
        "{V2_HOST}/autodiscover/autodiscover.json?Email={}&Protocol=Ews",
        urlencode(email)
    );
    let mut resp = agent
        .get(&url)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| EwsError::Transport(format!("autodiscover v2: {e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(EwsError::AutodiscoverFailed(format!(
            "v2 returned http {status}"
        )));
    }
    let body: Value = resp
        .body_mut()
        .read_json()
        .map_err(|e| EwsError::Malformed(format!("v2 body: {e}")))?;
    let protocol = body.get("Protocol").and_then(Value::as_str).unwrap_or("");
    if !protocol.eq_ignore_ascii_case("Ews") {
        return Err(EwsError::AutodiscoverFailed(format!(
            "v2 returned protocol {protocol:?}"
        )));
    }
    let url = body
        .get("Url")
        .and_then(Value::as_str)
        .ok_or_else(|| EwsError::AutodiscoverFailed("v2 missing Url".to_owned()))?;
    Ok(url.to_owned())
}

#[derive(Debug, Clone)]
enum PoxOutcome {
    EwsUrl(String),
    RedirectAddr(String),
    RedirectUrl(String),
    Failed,
}

fn pox_candidates(domain: &str) -> Vec<String> {
    let mut out = vec![
        format!("https://autodiscover.{domain}/autodiscover/autodiscover.xml"),
        format!("https://{domain}/autodiscover/autodiscover.xml"),
    ];
    let srv = srv_lookup(&format!("_autodiscover._tcp.{domain}"));
    out.extend(srv_candidates(domain, &srv));
    out
}

/// Autodiscover URLs for the SRV records found for `domain`. The request
/// carries the mailbox credentials, and plain DNS is not authenticated, so
/// only a target in the mailbox's own domain is used; one elsewhere (a
/// hosting provider's server) needs the EWS URL given with --url.
fn srv_candidates(domain: &str, records: &[SrvRecord]) -> Vec<String> {
    let mut out = Vec::new();
    for SrvRecord { target, port, .. } in records {
        let host = target.trim_end_matches('.');
        if !host_in_domain(host, domain) {
            eprintln!(
                "warning: autodiscover: not sending credentials to SRV target {host:?}, which is outside \
                 {domain}; pass the EWS URL with --url if that server is right"
            );
            continue;
        }
        let suffix = if *port == 443 {
            String::new()
        } else {
            format!(":{port}")
        };
        out.push(format!(
            "https://{host}{suffix}/autodiscover/autodiscover.xml"
        ));
    }
    out
}

fn host_in_domain(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
}

#[derive(Debug, Clone)]
struct SrvRecord {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
}

fn srv_lookup(qname: &str) -> Vec<SrvRecord> {
    let nameservers: Vec<std::net::SocketAddr> = resolv_conf_nameservers()
        .iter()
        .filter_map(|ns| ns.parse::<std::net::IpAddr>().ok())
        .map(|ip| std::net::SocketAddr::new(ip, 53))
        .collect();
    srv_query(&nameservers, qname, std::time::Duration::from_secs(3))
}

fn srv_query(
    nameservers: &[std::net::SocketAddr],
    qname: &str,
    timeout: std::time::Duration,
) -> Vec<SrvRecord> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    use std::time::Instant;

    if nameservers.is_empty() {
        return Vec::new();
    }
    // A random ID, a connected socket (the kernel drops datagrams from any
    // other address) and the checks in parse_srv_response keep a reply from
    // anyone but the nameserver asked, for this question, from being used.
    let mut id = [0u8; 2];
    if getrandom::fill(&mut id).is_err() {
        return Vec::new();
    }
    let txn_id = u16::from_be_bytes(id);
    let mut query = Vec::with_capacity(64);
    query.extend_from_slice(&txn_id.to_be_bytes());
    query.extend_from_slice(&0x0100u16.to_be_bytes());
    query.extend_from_slice(&1u16.to_be_bytes());
    query.extend_from_slice(&[0u8; 6]);
    encode_qname(&mut query, qname);
    query.extend_from_slice(&33u16.to_be_bytes());
    query.extend_from_slice(&1u16.to_be_bytes());

    let mut out: Vec<SrvRecord> = Vec::new();
    'servers: for &ns in nameservers {
        let local: IpAddr = if ns.is_ipv4() {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv6Addr::UNSPECIFIED.into()
        };
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(local, 0)) else {
            continue;
        };
        if socket.connect(ns).is_err() || socket.send(&query).is_err() {
            continue;
        }
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 1500];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
                continue 'servers;
            }
            let Ok(n) = socket.recv(&mut buf) else {
                continue 'servers;
            };
            match parse_srv_response(&buf[..n], txn_id, qname) {
                SrvReply::Records(records) => {
                    out = records;
                    break 'servers;
                }
                SrvReply::ServerFailed => continue 'servers,
                // Not the answer to this query: keep waiting for it.
                SrvReply::NotOurs => continue,
            }
        }
    }
    out.sort_by(|a, b| a.priority.cmp(&b.priority).then(b.weight.cmp(&a.weight)));
    out
}

fn resolv_conf_nameservers() -> Vec<String> {
    let path = std::path::Path::new("/etc/resolv.conf");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix("nameserver") {
            let ns = rest.trim();
            if !ns.is_empty() {
                out.push(ns.to_owned());
            }
        }
    }
    out
}

fn encode_qname(out: &mut Vec<u8>, qname: &str) {
    for label in qname.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
}

#[derive(Debug)]
enum SrvReply {
    /// The answer to our question (none on NXDOMAIN).
    Records(Vec<SrvRecord>),
    /// The nameserver answered our question with an error; try the next one.
    ServerFailed,
    /// Not a well-formed answer to the query we sent; ignore it.
    NotOurs,
}

fn parse_srv_response(buf: &[u8], txn_id: u16, qname: &str) -> SrvReply {
    parse_srv_reply(buf, txn_id, qname).unwrap_or(SrvReply::NotOurs)
}

fn parse_srv_reply(buf: &[u8], txn_id: u16, qname: &str) -> Option<SrvReply> {
    if buf.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    let is_response = flags & 0x8000 != 0;
    let opcode = (flags >> 11) & 0x0F;
    if u16::from_be_bytes([buf[0], buf[1]]) != txn_id || !is_response || opcode != 0 {
        return None;
    }
    let qd = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let an = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    if qd != 1 {
        return None;
    }
    let name = read_name(buf, 12)?;
    let mut cursor = skip_name(buf, 12)?;
    if cursor + 4 > buf.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([buf[cursor], buf[cursor + 1]]);
    let qclass = u16::from_be_bytes([buf[cursor + 2], buf[cursor + 3]]);
    if !name.eq_ignore_ascii_case(qname.trim_end_matches('.')) || qtype != 33 || qclass != 1 {
        return None;
    }
    cursor += 4;
    match flags & 0x000F {
        0 => {}
        3 => return Some(SrvReply::Records(Vec::new())),
        _ => return Some(SrvReply::ServerFailed),
    }
    let mut out: Vec<SrvRecord> = Vec::new();
    for _ in 0..an {
        cursor = skip_name(buf, cursor)?;
        if cursor + 10 > buf.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([buf[cursor], buf[cursor + 1]]);
        let rdlength = u16::from_be_bytes([buf[cursor + 8], buf[cursor + 9]]) as usize;
        cursor += 10;
        let rdata_end = cursor.checked_add(rdlength)?;
        if rdata_end > buf.len() {
            return None;
        }
        if rtype == 33 && rdlength >= 7 {
            let priority = u16::from_be_bytes([buf[cursor], buf[cursor + 1]]);
            let weight = u16::from_be_bytes([buf[cursor + 2], buf[cursor + 3]]);
            let port = u16::from_be_bytes([buf[cursor + 4], buf[cursor + 5]]);
            let target = read_name(buf, cursor + 6)?;
            out.push(SrvRecord {
                priority,
                weight,
                port,
                target,
            });
        }
        cursor = rdata_end;
    }
    Some(SrvReply::Records(out))
}

fn skip_name(buf: &[u8], mut cursor: usize) -> Option<usize> {
    loop {
        if cursor >= buf.len() {
            return None;
        }
        let len = buf[cursor];
        if len == 0 {
            return Some(cursor + 1);
        }
        if (len & 0xC0) == 0xC0 {
            return Some(cursor + 2);
        }
        cursor = cursor.checked_add(1 + len as usize)?;
    }
}

fn read_name(buf: &[u8], start: usize) -> Option<String> {
    let mut out = String::new();
    let mut cursor = start;
    let mut hops = 0;
    loop {
        if cursor >= buf.len() {
            return None;
        }
        let len = buf[cursor];
        if len == 0 {
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if cursor + 1 >= buf.len() {
                return None;
            }
            let pointer = ((len & 0x3F) as usize) << 8 | (buf[cursor + 1] as usize);
            hops += 1;
            if hops > 8 {
                return None;
            }
            cursor = pointer;
            continue;
        }
        cursor += 1;
        let end = cursor.checked_add(len as usize)?;
        if end > buf.len() {
            return None;
        }
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(std::str::from_utf8(&buf[cursor..end]).ok()?);
        cursor = end;
    }
    Some(out)
}

fn autodiscover_v1(
    agent: &Agent,
    url: &str,
    email: &str,
    auth_header: Option<&str>,
) -> Result<PoxOutcome, EwsError> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <Autodiscover xmlns=\"{POX_REQ_NS}\">\
         <Request><EMailAddress>{}</EMailAddress>\
         <AcceptableResponseSchema>{POX_RESP_NS}</AcceptableResponseSchema>\
         </Request></Autodiscover>",
        xml_escape(email)
    );
    let mut req = agent
        .post(url)
        .header("Content-Type", "text/xml; charset=utf-8");
    if let Some(h) = auth_header {
        req = req.header("Authorization", h);
    }
    let mut resp = req
        .send(body.as_bytes())
        .map_err(|e| EwsError::Transport(format!("v1 POST: {e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(EwsError::AutodiscoverFailed(format!(
            "{url} returned http {status}"
        )));
    }
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| EwsError::Malformed(format!("v1 body: {e}")))?;
    parse_pox_response(&bytes)
}

fn parse_pox_response(body: &[u8]) -> Result<PoxOutcome, EwsError> {
    let mut xml = NsReader::from_reader(body);
    xml.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut current: Option<&'static str> = None;
    let mut current_type: Option<String> = None;
    let mut ews_url: Option<String> = None;
    let mut redirect_addr: Option<String> = None;
    let mut redirect_url: Option<String> = None;
    let mut action: Option<String> = None;
    let mut cur = String::new();
    loop {
        buf.clear();
        let (_, ev) = xml.read_resolved_event_into(&mut buf)?;
        match ev {
            Event::Start(e) => {
                let local = e.local_name().as_ref().to_owned();
                cur.clear();
                if local.eq_ignore_ascii_case("Protocol") {
                    current_type = None;
                }
                if local.eq_ignore_ascii_case("Type") {
                    current = Some("type");
                } else if local.eq_ignore_ascii_case("EwsUrl") {
                    if matches!(current_type.as_deref(), Some("EXPR") | Some("EXCH")) {
                        current = Some("ewsUrl");
                    } else {
                        current = None;
                    }
                } else if local.eq_ignore_ascii_case("Action") {
                    current = Some("action");
                } else if local.eq_ignore_ascii_case("RedirectAddr") {
                    current = Some("redirectAddr");
                } else if local.eq_ignore_ascii_case("RedirectUrl") {
                    current = Some("redirectUrl");
                } else {
                    current = None;
                }
            }
            Event::End(e) => {
                let local = e.local_name().as_ref().to_owned();
                if let Some(field) = current.take() {
                    let text = std::mem::take(&mut cur);
                    match field {
                        "type" => current_type = Some(text),
                        "ewsUrl" => ews_url = Some(text),
                        "action" => action = Some(text),
                        "redirectAddr" => redirect_addr = Some(text),
                        "redirectUrl" => redirect_url = Some(text),
                        _ => {}
                    }
                }
                cur.clear();
                if local.eq_ignore_ascii_case("Protocol") {
                    current_type = None;
                }
            }
            Event::Text(t) => {
                cur.push_str(&t);
            }
            Event::CData(c) => {
                cur.push_str(&c);
            }
            Event::GeneralRef(g) => {
                if let Some(c) = entity_to_char(&g) {
                    cur.push(c);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if let Some(addr) = redirect_addr.filter(|_| action.as_deref() == Some("redirectAddr")) {
        return Ok(PoxOutcome::RedirectAddr(addr));
    }
    if let Some(url) = redirect_url.filter(|_| action.as_deref() == Some("redirectUrl")) {
        return Ok(PoxOutcome::RedirectUrl(url));
    }
    if let Some(url) = ews_url {
        return Ok(PoxOutcome::EwsUrl(url));
    }
    Ok(PoxOutcome::Failed)
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRV_QNAME: &str = "_autodiscover._tcp.example.com";

    fn srv_reply(id: u16, flags: u16, qname: &str, qtype: u16, targets: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(targets.len() as u16).to_be_bytes());
        out.extend_from_slice(&[0u8; 4]);
        encode_qname(&mut out, qname);
        out.extend_from_slice(&qtype.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        for target in targets {
            out.extend_from_slice(&[0xC0, 12]);
            out.extend_from_slice(&33u16.to_be_bytes());
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&300u32.to_be_bytes());
            let mut rdata = Vec::new();
            rdata.extend_from_slice(&0u16.to_be_bytes());
            rdata.extend_from_slice(&0u16.to_be_bytes());
            rdata.extend_from_slice(&443u16.to_be_bytes());
            encode_qname(&mut rdata, target);
            out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            out.extend_from_slice(&rdata);
        }
        out
    }

    fn targets(reply: SrvReply) -> Option<Vec<String>> {
        match reply {
            SrvReply::Records(r) => Some(r.into_iter().map(|r| r.target).collect()),
            _ => None,
        }
    }

    #[test]
    fn srv_reply_to_our_question_is_used() {
        let reply = srv_reply(0x4242, 0x8180, SRV_QNAME, 33, &["mail.example.com"]);
        assert_eq!(
            targets(parse_srv_response(&reply, 0x4242, SRV_QNAME)),
            Some(vec!["mail.example.com".to_owned()])
        );
        let upper = srv_reply(
            0x4242,
            0x8180,
            &SRV_QNAME.to_uppercase(),
            33,
            &["a.example.com"],
        );
        assert!(targets(parse_srv_response(&upper, 0x4242, SRV_QNAME)).is_some());
    }

    #[test]
    fn srv_reply_that_is_not_ours_is_ignored() {
        let id = 0x4242;
        for (why, reply) in [
            (
                "wrong id",
                srv_reply(0x1234, 0x8180, SRV_QNAME, 33, &["evil.example"]),
            ),
            (
                "a query, not a reply",
                srv_reply(id, 0x0100, SRV_QNAME, 33, &["evil.example"]),
            ),
            (
                "another name",
                srv_reply(
                    id,
                    0x8180,
                    "_autodiscover._tcp.evil.example",
                    33,
                    &["evil.example"],
                ),
            ),
            (
                "another type",
                srv_reply(id, 0x8180, SRV_QNAME, 1, &["evil.example"]),
            ),
            ("truncated header", vec![0x42, 0x42, 0x81]),
        ] {
            assert!(
                matches!(parse_srv_response(&reply, id, SRV_QNAME), SrvReply::NotOurs),
                "{why} must be ignored"
            );
        }
    }

    #[test]
    fn srv_reply_error_codes() {
        let nx = srv_reply(7, 0x8183, SRV_QNAME, 33, &[]);
        assert_eq!(targets(parse_srv_response(&nx, 7, SRV_QNAME)), Some(vec![]));
        let servfail = srv_reply(7, 0x8182, SRV_QNAME, 33, &["evil.example"]);
        assert!(matches!(
            parse_srv_response(&servfail, 7, SRV_QNAME),
            SrvReply::ServerFailed
        ));
    }

    #[test]
    fn srv_query_takes_only_the_nameservers_answer() {
        use std::net::UdpSocket;
        use std::time::Duration;

        let ns = UdpSocket::bind("127.0.0.1:0").unwrap();
        let ns_addr = ns.local_addr().unwrap();
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (_, client) = ns.recv_from(&mut buf).unwrap();
            let id = u16::from_be_bytes([buf[0], buf[1]]);
            // Another socket answers first, with the right ID and question.
            other
                .send_to(
                    &srv_reply(id, 0x8180, SRV_QNAME, 33, &["evil.example"]),
                    client,
                )
                .unwrap();
            // The nameserver sends a stale reply, then the real one.
            std::thread::sleep(Duration::from_millis(100));
            let stale = srv_reply(id.wrapping_add(1), 0x8180, SRV_QNAME, 33, &["evil.example"]);
            ns.send_to(&stale, client).unwrap();
            ns.send_to(
                &srv_reply(id, 0x8180, SRV_QNAME, 33, &["mail.example.com"]),
                client,
            )
            .unwrap();
        });
        let records = srv_query(&[ns_addr], SRV_QNAME, Duration::from_secs(5));
        server.join().unwrap();
        let got: Vec<&str> = records.iter().map(|r| r.target.as_str()).collect();
        assert_eq!(got, ["mail.example.com"]);
    }

    #[test]
    fn srv_targets_outside_the_mailbox_domain_get_no_credentials() {
        let record = |target: &str| SrvRecord {
            priority: 0,
            weight: 0,
            port: 443,
            target: target.to_owned(),
        };
        let records = [
            record("mail.example.com."),
            record("EXAMPLE.COM"),
            record("evil.example"),
            record("evilexample.com"),
            record("example.com.evil.example"),
        ];
        assert_eq!(
            srv_candidates("example.com", &records),
            [
                "https://mail.example.com/autodiscover/autodiscover.xml",
                "https://EXAMPLE.COM/autodiscover/autodiscover.xml",
            ]
        );
    }

    #[test]
    fn detects_fully_qualified_ews_url() {
        assert!(is_fully_qualified_ews_url(
            "https://outlook.office365.com/EWS/Exchange.asmx"
        ));
        assert!(is_fully_qualified_ews_url(
            "https://exchange.example.com/EWS/Exchange.asmx"
        ));
        assert!(!is_fully_qualified_ews_url(
            "http://outlook.office365.com/EWS/Exchange.asmx"
        ));
        assert!(!is_fully_qualified_ews_url(
            "https://outlook.office365.com/"
        ));
    }

    #[test]
    fn pox_response_extracts_ews_url() {
        let body = format!(
            "<?xml version=\"1.0\"?>\
             <Autodiscover xmlns=\"{POX_RESP_NS}\">\
             <Response><Account><Protocol><Type>EXPR</Type><EwsUrl>https://srv/EWS/Exchange.asmx</EwsUrl></Protocol></Account></Response></Autodiscover>"
        );
        match parse_pox_response(body.as_bytes()).unwrap() {
            PoxOutcome::EwsUrl(u) => assert_eq!(u, "https://srv/EWS/Exchange.asmx"),
            _ => panic!("expected EwsUrl"),
        }
    }

    #[test]
    fn pox_response_handles_redirect_addr() {
        let body = format!(
            "<?xml version=\"1.0\"?>\
             <Autodiscover xmlns=\"{POX_RESP_NS}\">\
             <Response><Account><Action>redirectAddr</Action><RedirectAddr>bob@other.com</RedirectAddr></Account></Response></Autodiscover>"
        );
        match parse_pox_response(body.as_bytes()).unwrap() {
            PoxOutcome::RedirectAddr(a) => assert_eq!(a, "bob@other.com"),
            _ => panic!("expected RedirectAddr"),
        }
    }
}
