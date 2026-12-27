use super::*;
use protocol::settings;

#[test]
fn the_device_transfer_proves_end_to_end() {
    prove::prove_device_transfer().unwrap();
}

#[test]
fn several_accounts_of_one_network_all_arrive() {
    prove::prove_device_transfer_accounts().unwrap();
}

#[test]
fn each_account_travels_in_the_stored_shape() {
    let teams = serde_json::json!({"client_id": "c", "tenants": [{"id": "a", "refresh_token": "ra"}, {"id": "b", "refresh_token": "rb"}]}).to_string();
    let own = own_sessions(Network::Teams, &teams);
    assert_eq!(own.len(), 2);
    for one in &own {
        // Each is a `tenants` list of its own tenant, which `accounts` and `combine` read.
        let accounts = crate::adapters::accounts(Network::Teams, one.session.expose()).unwrap();
        assert_eq!(accounts.iter().map(|signed| signed.account.as_str()).collect::<Vec<_>>(), [one.account.account.as_str()]);
    }
    let folded = crate::adapters::fold(Network::Teams, own[0].session.expose(), own[1].session.expose()).unwrap();
    assert_eq!(crate::adapters::accounts(Network::Teams, &folded).unwrap().len(), 2);
}

#[test]
fn a_pkce_pair_is_the_servers_shape() {
    let (verifier, challenge) = pkce().unwrap();
    assert_eq!(verifier.len(), 43);
    assert_eq!(URL_SAFE_NO_PAD.decode(&challenge).unwrap(), Sha256::digest(verifier.as_bytes()).to_vec());
    let (again, _) = pkce().unwrap();
    assert_ne!(*verifier, *again);
}

#[test]
fn the_network_matrix_is_the_designs() {
    use protocol::DeviceTransferMode::{Add, Move};
    for (network, add, move_) in [
        (Network::Discord, true, true),
        (Network::Slack, true, true),
        (Network::Teams, true, true),
        (Network::Telegram, true, true),
        (Network::Mattermost, true, true),
        (Network::Fluxer, true, true),
        (Network::Messages, false, true),
        (Network::Signal, false, false),
        (Network::Tiny, false, false),
    ] {
        assert_eq!(bundle::travels(network, Add), add, "{network:?} in Add mode");
        assert_eq!(bundle::travels(network, Move), move_, "{network:?} in Move mode");
    }
    assert!(bundle::caveat(Network::Slack).is_some_and(|words| words.contains("cookies")));
    assert!(bundle::caveat(Network::Signal).is_some_and(|words| words.contains("primary Signal phone")));
}

#[test]
fn a_custom_sound_must_be_a_wav_file() {
    assert!(apply::wav(b"RIFF\0\0\0\0WAVEfmt "));
    assert!(!apply::wav(b"ID3\x03\0\0\0\0\0\0\0\0"));
    assert!(!apply::wav(b"RIFF"));
}

#[test]
fn a_server_name_is_its_host() {
    assert_eq!(bundle::host_of("https://tiny.example:8443/path?x"), "tiny.example:8443");
    assert_eq!(bundle::host_of("tiny.example"), "tiny.example");
}

#[test]
fn a_bulk_spec_refuses_what_a_device_would_not_take() {
    let good = stream_ref(3, &[1u8; 32], 10, &[9u8; 32], 1);
    assert_eq!(BulkSpec::of(&good, 10).unwrap().stream_id, 3);
    assert!(BulkSpec::of(&good, 9).is_err(), "larger than the cap");
    let empty = stream_ref(3, &[1u8; 32], 0, &[9u8; 32], 1);
    assert!(BulkSpec::of(&empty, 10).is_err(), "empty");
    let mut bad = good.clone();
    bad.sha256 = "not base64!".into();
    assert!(BulkSpec::of(&bad, 10).is_err(), "no checksum");
}

#[test]
fn every_portable_key_is_storable_and_device_local_keys_never_travel() {
    // What the old device sends is filtered by `settings::transfers`; the new device checks it
    // again before storing. A device-local key is dropped on both sides.
    assert!(settings::transfers(settings::ACCENT, true, true));
    assert!(!settings::transfers(settings::INPUT, true, true));
    assert!(settings::transfers(settings::KEEP_RUNNING, true, true) && !settings::transfers(settings::KEEP_RUNNING, true, false));
}

#[test]
fn verifications_merge_additively_and_drop_junk() {
    let scratch = std::env::temp_dir().join(format!("chatd-transfer-verified-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let account = AccountKey { network: Network::Tiny, account: "me".into() };
    let mut first = BTreeMap::new();
    first.insert("ada".to_owned(), "AA01".to_owned());
    assert_eq!(crate::verified::merge_in(&scratch, &account, &first).unwrap(), 1);
    let mut second = BTreeMap::new();
    second.insert("ada".to_owned(), "ffff".to_owned());
    second.insert("bea".to_owned(), "bb02".to_owned());
    second.insert("../evil".to_owned(), "cc03".to_owned());
    second.insert("cy".to_owned(), "not hex".to_owned());
    assert_eq!(crate::verified::merge_in(&scratch, &account, &second).unwrap(), 1, "only bea is new and well formed");
    let _ = std::fs::remove_dir_all(scratch);
}

#[test]
fn an_idle_manager_answers_idle_and_refuses_out_of_turn() {
    struct Nothing;
    let host = prove::MemHost::new("idle").unwrap();
    let manager = Manager::with_options(host, Arc::new(|_: &DeviceTransferState| {}), Options { lan: false, relay: false, discovery: false, ..Options::default() });
    assert_eq!(manager.status(), DeviceTransferState::default());
    assert!(matches!(manager.handle(Request::TransferApply { settings_policy: DeviceTransferSettingsPolicy::Apply }), Some(Response::Error { .. })));
    assert!(matches!(
        manager.handle(Request::TransferApprove { digits: "123456".into(), mode: DeviceTransferMode::Add, selection: DeviceTransferSelection::default() }),
        Some(Response::Error { .. })
    ));
    // Nothing to listen with and no relay: refused in words, not a code nobody can reach.
    assert!(matches!(manager.handle(Request::TransferOffer { shell_prefs: PortableShellPrefs::default() }), Some(Response::Error { .. })));
    assert!(matches!(manager.handle(Request::TransferJoin { code: Some("tiny-transfer-1.AAAA".into()), lan_peer_id: None, pin: None, shell_prefs: None }), Some(Response::Error { .. })));
    assert!(manager.handle(Request::Ping).is_none());
    let _ = Nothing;
}
