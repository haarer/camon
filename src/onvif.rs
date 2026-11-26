//! Minimal hand-rolled ONVIF client: WS-Discovery (UDP multicast) +
//! SOAP with WS-Security UsernameToken/PasswordDigest.

use std::collections::BTreeMap;
use std::io;
use std::net::UdpSocket;
use std::time::Duration;

use base64::Engine as _;
use quick_xml::events::Event;
use quick_xml::Reader;
use rand::RngExt;
use sha1::Digest;
use sha1::Sha1;

#[derive(Clone)]
pub struct DiscoveredDevice {
    pub name: String,
    pub manufacturer: String,
    pub model: String,
    pub ip: String,
    pub port: u16,
}

fn now_utc() -> String {
    // ISO 8601 without fractional seconds, e.g. 2026-11-26T12:00:00Z
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A random UUID v4 (without the `urn:` prefix), used for WS-Addressing
/// MessageIDs. Must be a valid UUID: cameras reject `urn:uuid:` values that
/// aren't shaped like one.
fn random_id() -> String {
    let mut b: [u8; 16] = rand::rng().random();
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Build the WS-Security header + full SOAP envelope for an ONVIF body.
fn soap_envelope(dst: &str, body: &str, user: &str, password: &str) -> String {
    let created = now_utc();
    let nonce: [u8; 16] = rand::rng().random();
    let mut digest = Sha1::new();
    digest.update(nonce);
    digest.update(created.as_bytes());
    digest.update(password.as_bytes());
    let password_digest = base64::engine::general_purpose::STANDARD.encode(digest.finalize());
    let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(nonce);
    let msg_id = random_id();

    let auth = if user.is_empty() && password.is_empty() {
        String::new()
    } else {
        format!(
            "<wsse:Security xmlns:wsse=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd\" xmlns:wsu=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd\" s:mustUnderstand=\"1\">\
             <wsse:UsernameToken wsu:Id=\"ut-{msg_id}\">\
             <wsse:Username>{user}</wsse:Username>\
             <wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{password_digest}</wsse:Password>\
             <wsse:Nonce EncodingType=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary\">{nonce_b64}</wsse:Nonce>\
             <wsu:Created>{created}</wsu:Created>\
             </wsse:UsernameToken>\
             </wsse:Security>"
        )
    };

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
         xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\" \
         xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\">\
         <s:Header>\
         <a:MessageID>{msg_id}</a:MessageID>\
         <a:To s:mustUnderstand=\"1\">http://{dst}</a:To>\
         {auth}\
         </s:Header>\
         <s:Body>{body}</s:Body>\
         </s:Envelope>"
    )
}

fn post_soap(ip: &str, port: u16, path: &str, body: &str, user: &str, password: &str) -> Result<String, String> {
    let envelope = soap_envelope(&format!("{ip}:{port}"), body, user, password);
    let url = format!("http://{ip}:{port}{path}");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(&url)
        .header("Content-Type", "application/soap+xml; charset=utf-8")
        .body(envelope)
        .send()
        .map_err(|e| format!("{url}: {e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        // ONVIF puts the real fault detail in the body even on 400/500.
        let reason = fault_reason(&text);
        return Err(match reason {
            Some(r) => format!("{url}: {r} (http {status})"),
            None => {
                let cut = text.floor_char_boundary(text.len().min(300));
                format!("{url}: http {status}: {}", &text[..cut])
            }
        });
    }
    Ok(text)
}

/// Extract `<s:Reason><s:Text>..</s:Text>` or faultstring from a SOAP fault.
fn fault_reason(xml: &str) -> Option<String> {
    for tag in ["s:Text", "s:Reason", "faultstring", "faulttext", "Text"] {
        if let Some(start) = xml.find(&format!("<{tag}>")) {
            let rest = &xml[start + tag.len() + 2..];
            if let Some(end) = rest.find("</") {
                let text = rest[..end].trim();
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct Profile {
    pub token: String,
    pub name: String,
}

/// GetProfiles -> list of (token, name). Media service; some firmwares use /onvif/Media.
pub fn get_profiles(ip: &str, port: u16, user: &str, password: &str) -> Result<Vec<Profile>, String> {
    let body = "<trt:GetProfiles><trt:FixedProfile>false</trt:FixedProfile></trt:GetProfiles>";
    let xml = post_soap(ip, port, "/onvif/media", body, user, password)
        .or_else(|_| post_soap(ip, port, "/onvif/Media", body, user, password))?;
    parse_profiles(&xml)
}

fn parse_profiles(xml: &str) -> Result<Vec<Profile>, String> {
    let mut profiles = Vec::new();
    let mut reader = Reader::from_str(xml);
    let mut cur: Option<(String, String)> = None; // (token, name)
    let mut in_name = false; // inside <tt:Name> of the current Profiles
    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Eof => break,
            Event::Empty(e) if e.local_name().as_ref() == "Profiles" => {
                // <Profiles token="…"/> — self-closed, no name
                let t = attr_local(&e, "token");
                if !t.is_empty() {
                    profiles.push(Profile { token: t, name: String::new() });
                }
            }
            Event::Start(e) if e.local_name().as_ref() == "Profiles" => {
                let t = attr_local(&e, "token");
                let n = attr_local(&e, "Name");
                cur = Some((t, n));
            }
            Event::End(e) if e.local_name().as_ref() == "Profiles" => {
                if let Some((token, name)) = cur.take()
                    && !token.is_empty()
                {
                    profiles.push(Profile {
                        token,
                        name: name.trim().to_string(),
                    });
                }
            }
            Event::Start(e) if cur.is_some() && e.local_name().as_ref() == "Name" => {
                in_name = true;
            }
            Event::End(e) if e.local_name().as_ref() == "Name" => {
                in_name = false;
            }
            Event::Text(e) if in_name => {
                if let Some(c) = cur.as_mut() {
                    c.1.push_str(&e.xml10_content());
                }
            }
            Event::CData(e) if in_name => {
                if let Some(c) = cur.as_mut() {
                    c.1.push_str(&e.into_inner());
                }
            }
            // quick-xml emits &amp; / &#38; etc. as separate events; decode them
            // by re-running unescape on the reference text.
            Event::GeneralRef(r) if in_name => {
                if let Some(c) = cur.as_mut() {
                    let raw = r.into_inner();
                    match quick_xml::escape::unescape(&format!("&{raw};")) {
                        Ok(decoded) => c.1.push_str(&decoded),
                        Err(_) => {
                            c.1.push('&');
                            c.1.push_str(&raw);
                            c.1.push(';');
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(profiles)
}

/// Attribute of a start tag, matched on its local name; "" when absent.
fn attr_local(e: &quick_xml::events::BytesStart, want: &str) -> String {
    for attr in e.attributes().flatten() {
        if attr.key.local_name().as_ref() == want {
            return quick_xml::escape::unescape(&attr.value)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| attr.value.into_owned());
        }
    }
    String::new()
}

/// GetStreamUri for a profile -> rtsp://...
pub fn get_stream_uri(
    ip: &str,
    port: u16,
    user: &str,
    password: &str,
    profile_token: &str,
) -> Result<String, String> {
    let body = format!(
        "<trt:GetStreamUri><trt:StreamSetup>\
         <tt:Stream xmlns:tt=\"http://www.onvif.org/ver10/schema\">RTP-Unicast</tt:Stream>\
         <tt:Transport xmlns:tt=\"http://www.onvif.org/ver10/schema\">\
         <tt:Protocol>RTSP</tt:Protocol></tt:Transport>\
         </trt:StreamSetup>\
         <trt:ProfileToken>{profile_token}</trt:ProfileToken></trt:GetStreamUri>"
    );
    let xml = post_soap(ip, port, "/onvif/media", &body, user, password)
        .or_else(|_| post_soap(ip, port, "/onvif/Media", &body, user, password))?;
    extract_tag(&xml, "Uri").ok_or_else(|| "GetStreamUri: no Uri in response".to_string())
}

fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    for prefix in ["", "tds:", "trt:", "tt:"] {
        let needle = if prefix.is_empty() {
            open.clone()
        } else {
            format!("<{prefix}{tag}>")
        };
        if let Some(start) = xml.find(&needle) {
            let rest = &xml[start + needle.len()..];
            if let Some(end) = rest.find("</") {
                let v = rest[..end].trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    // quick-xml based fallback for namespaced tags like <tt:Uri>
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event().ok()? {
            Event::Eof => return None,
            Event::Start(e) if e.local_name().as_ref() == tag => {
                let mut text = String::new();
                loop {
                    match reader.read_event().ok()? {
                        Event::Text(t) => text.push_str(&t.xml10_content()),
                        Event::End(_) => break,
                        Event::Eof => return None,
                        _ => {}
                    }
                }
                let text = text.trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// WS-Discovery
// ---------------------------------------------------------------------------

const WS_DISCOVERY_ADDR: (&str, u16) = ("239.255.255.250", 3702);
// The Probe envelope's BODY must be in the WS-Discovery namespace, not the
// addressing one. Cameras dispatch on this namespace and silently drop any
// other body — the usual cause of "zero devices found".
const WS_DISCOVERY_NS: &str = "http://schemas.xmlsoap.org/ws/2005/04/discovery";

fn probe_message(msg_id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
         xmlns:d=\"{WS_DISCOVERY_NS}\" \
         xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\">\
         <s:Header>\
         <a:MessageID>urn:uuid:{msg_id}</a:MessageID>\
         <a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>\
         <a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action>\
         </s:Header>\
         <s:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></s:Body>\
         </s:Envelope>"
    )
}

fn parse_discovery_match(xml: &str, src_ip: &str) -> Option<DiscoveredDevice> {
    let xaddrs = extract_tag(xml, "XAddrs")?;
    let scopes = extract_all_tags(xml, "Scopes");
    let mut name = extract_tag(xml, "Name").unwrap_or_default();
    // Scopes look like: ...onvif://www.onvif.org/Name/AXIS%20M30... /hardware/model
    let mut manufacturer = String::new();
    let mut model = String::new();
    for scope in scopes.split_whitespace() {
        let parts: Vec<&str> = scope.split('/').collect();
        for (i, p) in parts.iter().enumerate() {
            if p.eq_ignore_ascii_case("name") && i + 1 < parts.len() && name.is_empty() {
                name = percent_decode(parts[i + 1]);
            }
            if p.eq_ignore_ascii_case("hardware") && i + 1 < parts.len() {
                model = percent_decode(parts[i + 1]);
            }
            if p.eq_ignore_ascii_case("manufacturer") && i + 1 < parts.len() {
                manufacturer = percent_decode(parts[i + 1]);
            }
        }
    }
    let (host, port) = xaddrs
        .split_whitespace()
        .next()
        .and_then(|u| u.strip_prefix("http://"))
        .map(|rest| match rest.find('/') {
            Some(i) => (&rest[..i], 80u16),
            None => (rest, 80),
        })
        .map(|(h, p)| {
            if let Some((hp, pp)) = h.split_once(':') {
                (hp.to_string(), pp.parse().unwrap_or(p))
            } else {
                (h.to_string(), p)
            }
        })
        .unwrap_or((src_ip.to_string(), 80));
    Some(DiscoveredDevice {
        name,
        manufacturer,
        model,
        ip: host,
        port,
    })
}

/// True if this response carries a `RelatesTo` header that does NOT reference
/// `msg_id` — i.e. it answers somebody else's probe. Absence of `RelatesTo`
/// (some firmwares omit it) is treated as "ours".
fn references_other_probe(xml: &str, msg_id: &str) -> bool {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Err(_) | Ok(Event::Eof) => return false,
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() != "RelatesTo" {
                    continue;
                }
                return match reader.read_event() {
                    Ok(Event::Text(t)) => !t.xml10_content().contains(msg_id),
                    Ok(Event::Empty(_)) => false,
                    _ => false,
                };
            }
            _ => {}
        }
    }
}

fn extract_all_tags(xml: &str, tag: &str) -> String {
    let mut out = String::new();
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Err(_) | Ok(Event::Eof) => break,
            Ok(Event::Start(e)) if e.local_name().as_ref() == tag => {
                let mut text = String::new();
                loop {
                    match reader.read_event() {
                        Ok(Event::Text(t)) => text.push_str(&t.xml10_content()),
                        Ok(Event::End(_)) | Err(_) | Ok(Event::Eof) => break,
                        _ => {}
                    }
                }
                out.push_str(text.trim());
                out.push(' ');
            }
            _ => {}
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Local IPv4 addresses worth probing from (skips loopback).
fn probe_interfaces() -> Vec<std::net::Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if !i.is_loopback() && !i.is_link_local() => Some(v4.ip),
            _ => None,
        })
        .collect()
}

/// Probe the network for ONVIF NetworkVideoTransmitters within `secs` seconds.
///
/// The probe goes out **every** local interface (round-robin per retransmit)
/// and the group is joined on all of them: on a multi-NIC host (VPN, Docker/
/// UTM bridges — typical on macOS) a default-route-only probe never reaches
/// cameras behind the other interface, which looks like "no cameras found".
pub fn discover(secs: u64) -> Result<Vec<DiscoveredDevice>, String> {
    use socket2::SockRef;

    let (addr, port) = WS_DISCOVERY_ADDR;
    let socket = UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| format!("bind UDP socket: {e}"))?;
    let _ = socket.set_read_timeout(Some(Duration::from_millis(300)));
    let sock = SockRef::from(&socket);
    let mc = std::net::Ipv4Addr::new(239, 255, 255, 250);
    let ifaces = probe_interfaces();
    for ip in &ifaces {
        // Join on this interface so replies arrive even when it's not the one
        // the default route picks. Already-joined (same group twice on the
        // default iface) just returns an error we ignore.
        let _ = sock.join_multicast_v4(&mc, ip);
    }
    // One MessageID for the whole run: cameras echo it back as wsa:RelatesTo in
    // each ProbeMatch, letting us ignore our own probe (which we can hear when
    // IP_MULTICAST_LOOP is on) and matches aimed at someone else's probe.
    let msg_id = random_id();
    let msg = probe_message(&msg_id);
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    let mut last_probe = std::time::Instant::now() - Duration::from_secs(10);
    let mut seen: BTreeMap<String, DiscoveredDevice> = BTreeMap::new();
    let mut buf = [0u8; 65535];
    let mut iface_round = 0usize;
    loop {
        // WS-Discovery over UDP is lossy (multicast, no retransmit): repeat the
        // probe about every second; each round, pin the socket to one
        // interface and send, so every NIC is covered within a few seconds.
        if last_probe.elapsed() >= Duration::from_millis(1000) {
            if ifaces.is_empty() {
                let _ = socket.send_to(msg.as_bytes(), (addr, port));
            } else {
                for k in 0..ifaces.len().min(4) {
                    let ip = ifaces[(iface_round + k) % ifaces.len()];
                    let _ = sock.set_multicast_if_v4(&ip);
                    let _ = socket.send_to(msg.as_bytes(), (addr, port));
                }
                iface_round += 1;
            }
            last_probe = std::time::Instant::now();
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                let xml = String::from_utf8_lossy(&buf[..n]);
                if !xml.contains("ProbeMatch") && !xml.contains("Hello") {
                    continue;
                }
                // Drop ProbeMatches that explicitly answer a different probe
                // (another tool probing on the same LAN). No RelatesTo header
                // at all is accepted — quirky firmwares omit it.
                if xml.contains("ProbeMatch") && references_other_probe(&xml, &msg_id) {
                    continue;
                }
                if let Some(dev) = parse_discovery_match(&xml, &src.ip().to_string()) {
                    seen.entry(dev.ip.clone()).or_insert(dev);
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut
                    || e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Ok(seen.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_body_is_in_discovery_namespace() {
        // Regression: the Probe body was bound to the *addressing* namespace
        // (a:Probe), which made every camera silently ignore us → 0 devices.
        let xml = probe_message("test-msg-id");
        let mut reader = quick_xml::NsReader::from_str(&xml);
        let mut found: Vec<(String, String)> = Vec::new();
        loop {
            let (res, ev) = reader.read_resolved_event().unwrap();
            if let Event::Start(ref e) = ev
                && let quick_xml::name::ResolveResult::Bound(ns) = res
            {
                found.push((ns.0.to_string(), e.local_name().as_ref().to_string()));
            }
            if matches!(ev, Event::Eof) {
                break;
            }
        }
        let probe = found
            .iter()
            .find(|(_, local)| local == "Probe")
            .expect("Probe element present");
        assert_eq!(probe.0, WS_DISCOVERY_NS);
        let types = found
            .iter()
            .find(|(_, local)| local == "Types")
            .expect("Types element present");
        assert_eq!(types.0, WS_DISCOVERY_NS);
    }

    #[test]
    fn random_id_is_uuid_v4() {
        let id = random_id();
        let groups: Vec<&str> = id.split('-').collect();
        assert_eq!(
            groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert_eq!(&groups[2][0..1], "4");
        assert!("89ab".contains(&groups[3][0..1]));
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
    }

    #[test]
    fn relates_to_other_probe_is_detected() {
        let ours = "<s:Envelope><s:Header><a:RelatesTo>urn:uuid:mine</a:RelatesTo></s:Header><s:Body/></s:Envelope>";
        assert!(!references_other_probe(ours, "mine"));
        let theirs = "<s:Envelope><s:Header><a:RelatesTo>urn:uuid:other</a:RelatesTo></s:Header><s:Body/></s:Envelope>";
        assert!(references_other_probe(theirs, "mine"));
        // No RelatesTo at all (quirky firmware) → accepted.
        assert!(!references_other_probe(
            "<s:Envelope><s:Body><d:ProbeMatches/></s:Body></s:Envelope>",
            "mine"
        ));
    }

    #[test]
    fn ws_security_digest_matches_reference() {
        // Independently computed with Python:
        // base64(sha1(nonce + created + password)), nonce = 1..16
        let nonce: [u8; 16] = std::array::from_fn(|i| (i + 1) as u8);
        let created = "2026-11-26T12:00:00Z";
        let mut d = Sha1::new();
        d.update(nonce);
        d.update(created.as_bytes());
        d.update(b"hunter2");
        let digest = base64::engine::general_purpose::STANDARD.encode(d.finalize());
        assert_eq!(digest, "knJKN62grgfPaYDrC/H+0L0bcYM=");
    }

    #[test]
    fn discovery_match_parses_name_model_host_port() {
        let xml = r#"<s:Envelope><s:Body><d:ProbeMatches>
          <d:ProbeMatch>
            <a:EndpointReference><a:Address>urn:uuid:x</a:Address></a:EndpointReference>
            <d:Types>dn:NetworkVideoTransmitter</d:Types>
            <d:Scopes>onvif://www.onvif.org/name/AXIS%20M30 onvif://www.onvif.org/hardware/M30 onvif://www.onvif.org/manufacturer/AXIS</d:Scopes>
            <d:XAddrs>http://192.168.1.51:8080/onvif/device_service</d:XAddrs>
          </d:ProbeMatch>
        </d:ProbeMatches></s:Body></s:Envelope>"#;
        let dev = parse_discovery_match(xml, "192.168.1.51").expect("should parse");
        assert_eq!(dev.name, "AXIS M30");
        assert_eq!(dev.model, "M30");
        assert_eq!(dev.manufacturer, "AXIS");
        assert_eq!(dev.ip, "192.168.1.51");
        assert_eq!(dev.port, 8080);
    }

    #[test]
    fn discovery_match_falls_back_to_source_ip() {
        let xml = "<x><XAddrs>rtsp://weird</XAddrs></x>";
        let dev = parse_discovery_match(xml, "10.0.0.9").expect("should parse");
        assert_eq!(dev.ip, "10.0.0.9");
        assert_eq!(dev.port, 80);
    }

    #[test]
    fn profiles_parse_tokens_names_entities_and_selfclose() {
        let xml = r#"<?xml version="1.0"?>
          <s:Envelope><s:Body><trt:GetProfilesResponse>
            <trt:Profiles token="P1"><tt:Name>Main &amp; Stream</tt:Name><tt:VideoSource><tt:Resolution><tt:Width>1920</tt:Width></tt:Resolution></tt:VideoSource></trt:Profiles>
            <trt:Profiles token="P2"><tt:Name><![CDATA[Sub <2>]]></tt:Name></trt:Profiles>
            <trt:Profiles token="P3"/>
            <trt:Profiles token=""><tt:Name>ignored</tt:Name></trt:Profiles>
          </trt:GetProfilesResponse></s:Body></s:Envelope>"#;
        let profiles = parse_profiles(xml).expect("parse");
        assert_eq!(profiles.len(), 3, "empty-token profile must be skipped: {profiles:?}");
        assert_eq!(profiles[0].token, "P1");
        assert_eq!(profiles[0].name, "Main & Stream");
        assert_eq!(profiles[1].token, "P2");
        assert_eq!(profiles[1].name, "Sub <2>");
        assert_eq!(profiles[2].token, "P3");
        assert_eq!(profiles[2].name, "");
    }

    #[test]
    fn discovered_device_already_added_is_matched_by_ip_and_port() {
        use crate::app::CamonApp;
        use crate::config::Camera;
        let existing = vec![Camera {
            name: "Front".into(),
            ip: "192.168.1.42".into(),
            port: 80,
            username: String::new(),
            password: String::new(),
            profile_token: None,
            rtsp_url: None,
        }];
        let dev = DiscoveredDevice {
            name: "Front".into(),
            manufacturer: String::new(),
            model: String::new(),
            ip: "192.168.1.42".into(),
            port: 80,
        };
        assert!(CamonApp::camera_exists(&existing, &dev));
        // same ip, different ONVIF port -> different device, may be added
        let dev2 = DiscoveredDevice { port: 8080, ..dev.clone() };
        assert!(!CamonApp::camera_exists(&existing, &dev2));
        // same ip+port but a manually-added camera with an RTSP override still
        // matches (ip/port identity), so discovery can't add it twice.
        assert!(CamonApp::camera_exists(
            &[Camera {
                rtsp_url: Some("rtsp://x/y".into()),
                ..existing[0].clone()
            }],
            &dev
        ));
    }

    #[test]
    fn soap_envelope_shape() {
        let e = soap_envelope("1.2.3.4:80", "<x/>", "user", "pw");
        assert!(e.contains("<a:To s:mustUnderstand=\"1\">http://1.2.3.4:80</a:To>"));
        assert!(e.contains("<wsse:Username>user</wsse:Username>"));
        assert!(e.contains("PasswordDigest\">"));
        // unauthenticated -> no Security header
        let e2 = soap_envelope("h", "<x/>", "", "");
        assert!(!e2.contains("wsse:Security"));
    }
}

