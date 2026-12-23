#![no_main]
//! E4 / M10 target 8: pre-auth LAN UDP discovery beacons and probes, HTTP rendezvous leases and
//! read-authorization headers, host/origin/rendezvous URL sanitizers, and iroh P2P tickets /
//! custom relay URLs (`crates/core/src/discovery.rs` and `crates/core/src/transport.rs`).
//!
//! Input: the first byte picks the mode (modulo 7).
//! - 0: UDP discovery probe and `MasterBeacon` JSON (`parse_probe`, `beacon_reply`,
//!   `MasterBeacon::from_bytes`, `verify`, `normalize_beacon_source`, `accept_verified_beacon`).
//! - 1: `RendezvousLease` JSON (`verify`, `verify_key_signature`, `to_beacon`, plus a signed-lease
//!   round-trip so the fuzzer exercises host/origin/signature invariants past the MAC check).
//! - 2: Rendezvous read-authorization header (`verify_rendezvous_read_auth`, `is_valid_lease_key`)
//!   with both fuzzer-supplied keys and the fixed test cluster's derived Ed25519 key.
//! - 3: Host, `host:port`, HTTP origin, rendezvous URL, and candidate-host sanitizers
//!   (`is_valid_host`, `sanitize_host_port`, `sanitize_http_origin`, `parse_rendezvous_url`,
//!   `parse_candidate_hosts`).
//! - 4: Iroh P2P endpoint tickets (`parse_p2p_ticket`, `serialize_p2p_ticket`) and custom relay
//!   URL validation (`validate_relay_url`).
//! - 5: The HTTP replies to the two discovery probes (`parse_status_probe_response`,
//!   `parse_signed_probe_response`).
//! - 6: The HTTP reply to a rendezvous lookup (`parse_rendezvous_response`) and the reply that
//!   `ox-mode dev status` reads from the local dashboard port.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use libfuzzer_sys::fuzz_target;
use rusty_grid_cli::mode_cli::fuzzing::local_status_response;
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::discovery::{
    accept_verified_beacon, beacon_reply, build_auth_probe, derive_rendezvous_key, is_valid_host,
    is_valid_lease_key, normalize_beacon_source, parse_candidate_hosts, parse_probe,
    parse_rendezvous_response, parse_rendezvous_url, parse_signed_probe_response,
    parse_status_probe_response, sanitize_host_port, sanitize_http_origin,
    verify_rendezvous_read_auth, DiscoveryProbe, MasterBeacon, RendezvousLease,
    DISCOVERY_PROBE_NONCE_LEN, DISCOVERY_SERVICE_NAME,
};
use rusty_grid_core::transport::{parse_p2p_ticket, serialize_p2p_ticket, validate_relay_url};
use rusty_grid_fuzz::TEST_SECRET;

fn test_secret() -> ClusterSecret {
    ClusterSecret::from_bytes(&TEST_SECRET).expect("test secret")
}

fn check_udp_discovery(rest: &[u8]) {
    let secret = test_secret();
    let sample_beacon = MasterBeacon::new(
        "192.0.2.10:8088",
        "http://192.0.2.10:8080",
        "fuzz-master",
        2,
    );

    if let Some(probe) = parse_probe(rest) {
        if let DiscoveryProbe::Authenticated { nonce } = probe {
            assert_eq!(
                parse_probe(&build_auth_probe(&nonce)),
                Some(DiscoveryProbe::Authenticated { nonce })
            );
        }
        let reply = beacon_reply(rest, sample_beacon.clone(), Some(&secret))
            .expect("accepted probe produces a beacon reply");
        let parsed = MasterBeacon::from_bytes(&reply).expect("beacon reply parses back");
        if let DiscoveryProbe::Authenticated { nonce } = probe {
            assert!(
                parsed.verify(&secret, &nonce),
                "signed reply must verify for the probe nonce"
            );
        }
        let unsigned = beacon_reply(rest, sample_beacon, None)
            .expect("accepted probe produces an unsigned reply");
        let parsed_unsigned =
            MasterBeacon::from_bytes(&unsigned).expect("unsigned reply parses back");
        assert!(parsed_unsigned.mac.is_none());
    } else {
        assert!(beacon_reply(rest, sample_beacon, Some(&secret)).is_none());
    }

    if let Some(beacon) = MasterBeacon::from_bytes(rest) {
        assert_eq!(beacon.service, DISCOVERY_SERVICE_NAME);
        let encoded = beacon.to_bytes().expect("accepted beacon serializes");
        let again = MasterBeacon::from_bytes(&encoded).expect("serialized beacon parses back");
        assert_eq!(again, beacon);

        let nonce = [0x42u8; DISCOVERY_PROBE_NONCE_LEN];
        let _ = beacon.verify(&secret, &nonce);

        let lan_from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 55)), 48489);
        let local_from = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 48489);

        if let Some(norm) = normalize_beacon_source(beacon.clone(), lan_from) {
            assert!(
                norm.cluster_addr.starts_with("192.0.2.55:"),
                "unsigned beacon must rewrite host to UDP source IP, got {}",
                norm.cluster_addr
            );
            assert!(sanitize_host_port(&norm.cluster_addr).is_some());
        }
        if let Some(norm_local) = normalize_beacon_source(beacon.clone(), local_from) {
            assert!(norm_local.cluster_addr.starts_with("127.0.0.1:"));
            assert!(sanitize_host_port(&norm_local.cluster_addr).is_some());
        }
        if let Some(acc) = accept_verified_beacon(beacon.clone(), lan_from) {
            let host = acc
                .cluster_addr
                .rsplit_once(':')
                .map(|(h, _)| {
                    h.strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(h)
                })
                .expect("accepted beacon must have host:port");
            assert!(
                !host.eq_ignore_ascii_case("localhost"),
                "LAN verified beacon must not advertise localhost: {}",
                acc.cluster_addr
            );
            if let Ok(ip) = host.parse::<IpAddr>() {
                assert!(
                    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast(),
                    "LAN verified beacon must not advertise loopback/unspecified/multicast: {}",
                    acc.cluster_addr
                );
            }
        }
        let _ = accept_verified_beacon(beacon, local_from);
    }
}

fn check_rendezvous_lease(rest: &[u8]) {
    let Ok(mut lease) = serde_json::from_slice::<RendezvousLease>(rest) else {
        return;
    };
    let secret = test_secret();
    let _ = lease.verify(&secret, 300);
    let _ = lease.verify(&secret, u64::MAX);
    if lease.verify_key_signature(300) {
        assert_eq!(lease.service, DISCOVERY_SERVICE_NAME);
        assert!(lease.ttl_secs > 0);
        assert!(sanitize_host_port(&lease.cluster_addr).is_some());
        assert!(lease.web_ui_url.is_empty() || sanitize_http_origin(&lease.web_ui_url).is_some());
    }
    let _ = lease.verify_key_signature(u64::MAX);
    if let Some(ref k) = lease.lease_key {
        let _ = is_valid_lease_key(k);
    }
    let _ = lease.to_beacon();

    // Sign a fresh copy so the fuzzer exercises signature/sanitization checks past the MAC gate.
    lease.ttl_secs = 60;
    lease.timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    lease.sign(&secret);
    if lease.service == DISCOVERY_SERVICE_NAME {
        assert!(
            lease.verify(&secret, 300),
            "freshly signed lease must verify"
        );
        let addr_ok = sanitize_host_port(&lease.cluster_addr).is_some();
        let web_ok =
            lease.web_ui_url.is_empty() || sanitize_http_origin(&lease.web_ui_url).is_some();
        assert_eq!(
            lease.verify_key_signature(300),
            addr_ok && web_ok,
            "key_signature acceptance must match host/origin sanitization"
        );
    } else {
        assert!(!lease.verify(&secret, 300));
        assert!(!lease.verify_key_signature(300));
    }
}

fn check_read_auth(rest: &[u8]) {
    let secret = test_secret();
    let valid_key = derive_rendezvous_key(&secret);
    assert!(is_valid_lease_key(&valid_key));

    let text = String::from_utf8_lossy(rest);
    if is_valid_lease_key(&text) {
        assert!(!text.is_empty() && text.len() <= 64);
        assert!(
            !text.contains(['/', '?', '#', '&', ' ']),
            "valid lease key must be URL-query safe: {text}"
        );
    }

    let (k, h) = match text.split_once('\n') {
        Some((k, h)) => (k, h),
        None => (text.as_ref(), text.as_ref()),
    };
    let _ = verify_rendezvous_read_auth(k, h, 300);
    let _ = verify_rendezvous_read_auth(k, h, u64::MAX);
    let _ = verify_rendezvous_read_auth(&valid_key, &text, 300);
    let _ = verify_rendezvous_read_auth(&valid_key, &text, u64::MAX);
}

fn check_sanitizers(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    let _ = is_valid_host(&text);

    if let Some(canon) = sanitize_host_port(&text) {
        assert_eq!(
            sanitize_host_port(&canon).as_deref(),
            Some(canon.as_str()),
            "sanitize_host_port must be idempotent: {canon}"
        );
        assert!(
            !canon.bytes().any(|b| b.is_ascii_control()
                || b.is_ascii_whitespace()
                || b"/\"'<>?".contains(&b)),
            "sanitized host:port contains unsafe byte: {canon}"
        );
    }

    if let Some(origin) = sanitize_http_origin(&text) {
        assert!(
            origin.starts_with("http://") || origin.starts_with("https://"),
            "origin must have http/https scheme: {origin}"
        );
        assert_eq!(
            sanitize_http_origin(&origin).as_deref(),
            Some(origin.as_str()),
            "sanitize_http_origin must be idempotent: {origin}"
        );
        assert!(
            !origin.bytes().any(|b| b.is_ascii_control()
                || b.is_ascii_whitespace()
                || b"?#@\"'<>".contains(&b)),
            "sanitized origin contains unsafe byte: {origin}"
        );
    }

    if let Ok((host, port, path)) = parse_rendezvous_url(&text) {
        assert_ne!(port, 0);
        assert!(is_valid_host(&host));
        assert!(!host.contains('@'));
        assert!(!path.contains(['?', '#']));
        assert!(
            !text
                .trim()
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://")),
            "parse_rendezvous_url must never accept https://"
        );
    }

    let _ = parse_candidate_hosts(&text);
}

fn check_p2p_ticket_and_relay(rest: &[u8]) {
    let Ok(text) = std::str::from_utf8(rest) else {
        return;
    };
    if let Ok(addr) = parse_p2p_ticket(text) {
        let encoded = serialize_p2p_ticket(&addr).expect("accepted ticket serializes");
        let again = parse_p2p_ticket(&encoded).expect("serialized ticket parses back");
        assert_eq!(again, addr);
    }
    if let Ok(url) = validate_relay_url(text) {
        assert_eq!(url.scheme(), "https", "relay URL must require https");
        assert!(url.username().is_empty() && url.password().is_none());
        assert!(url.host_str().is_some_and(|h| !h.is_empty()));
        assert!(url.query().is_none() && url.fragment().is_none());
    }
}

/// A beacon taken from a reply must name an address that can be dialled, and no unsafe origin.
fn check_beacon(beacon: &MasterBeacon) {
    assert!(
        sanitize_host_port(&beacon.cluster_addr).is_some(),
        "unusable cluster address {}",
        beacon.cluster_addr
    );
}

fn check_probe_replies(rest: &[u8]) {
    let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 8080);
    if let Some(beacon) = parse_status_probe_response("192.0.2.10", 8080, rest) {
        check_beacon(&beacon);
        assert!(sanitize_http_origin(&beacon.web_ui_url).is_some());
    }
    let nonce = [0x42u8; DISCOVERY_PROBE_NONCE_LEN];
    if let Some(beacon) =
        parse_signed_probe_response("192.0.2.10", rest, &test_secret(), &nonce, peer)
    {
        assert!(rest.starts_with(b"HTTP/1.1 200") || rest.starts_with(b"HTTP/1.0 200"));
        check_beacon(&beacon);
    }
}

fn check_lookup_replies(rest: &[u8]) {
    if let Some(beacon) = parse_rendezvous_response(rest, None) {
        assert!(rest.starts_with(b"HTTP/1.1 200") || rest.starts_with(b"HTTP/1.0 200"));
        check_beacon(&beacon);
    }
    if parse_rendezvous_response(rest, Some(&test_secret())).is_some() {
        assert!(
            parse_rendezvous_response(rest, None).is_some(),
            "a secret only narrows what is accepted"
        );
    }
    if let Ok((_, challenge, body)) = local_status_response(rest) {
        let text = String::from_utf8_lossy(rest);
        assert!(text.ends_with(&body));
        assert!(!challenge || text.contains("Bearer realm=\"OxideSwarm\""));
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 7 {
        0 => check_udp_discovery(rest),
        1 => check_rendezvous_lease(rest),
        2 => check_read_auth(rest),
        3 => check_sanitizers(rest),
        4 => check_p2p_ticket_and_relay(rest),
        5 => check_probe_replies(rest),
        _ => check_lookup_replies(rest),
    }
});
