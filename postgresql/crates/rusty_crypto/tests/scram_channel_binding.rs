//! SCRAM-SHA-256 channel binding (`tls-server-end-point`, RFC 5929) tests.

use rusty_crypto::{
    CryptoError, ScramClient, ScramServer, Sha256, base64_encode, hex_decode,
    scram_sha256_verifier, tls_server_end_point,
};

const ED_CERT_DER: &str = "30820210308201c2a003020102021433b102386e70ab48d0bc2da04121a1820b5938b0300506032b65703059310b300906035504061302555331193017060355040a0c10527573747920506f737467726553514c310f300d060355040b0c0643727970746f311e301c06035504030c1572757374792d656432353531392e6578616d706c65301e170d3236313232323232353432325a170d3237313232323232353432325a3059310b300906035504061302555331193017060355040a0c10527573747920506f737467726553514c310f300d060355040b0c0643727970746f311e301c06035504030c1572757374792d656432353531392e6578616d706c65302a300506032b657003210075ce869b8bce629b3e70446f27a591ad626185c3c258e9fd86700e33e335f25aa3819b308198301d0603551d0e041604149351c8c6734c28cc1b2c28b74cebd4b1e2184bf0301f0603551d230418301680149351c8c6734c28cc1b2c28b74cebd4b1e2184bf0300f0603551d130101ff040530030101ff30450603551d11043e303c821572757374792d656432353531392e6578616d706c65820b616c742e6578616d706c6587047f000001871020010db8000000000000000000000001300506032b6570034100df555bdf164b9a10a91b9cc1f682be6b85ac293c095ee2d71faf2bbe0874591ccbf04fcfb760837555ce46213f648861437f18b1c07f1ad20238cff24812710e";

fn certificate_der() -> Vec<u8> {
    hex_decode(ED_CERT_DER).expect("embedded certificate is valid hex")
}

fn verifier() -> String {
    scram_sha256_verifier("secret", b"0123456789abcdef", 4096).expect("verifier")
}

#[test]
fn channel_binding_roundtrip() {
    let binding = b"\x01\x02\x03\x04tls-server-end-point";
    let mut server = ScramServer::new_with_channel_binding(&verifier(), "srvnonce", Some(binding))
        .expect("server");
    let mut client =
        ScramClient::new_with_channel_binding("alice", "secret", "clinonce", Some(binding))
            .expect("client");

    assert!(
        client
            .client_first()
            .starts_with("p=tls-server-end-point,,")
    );

    let server_first = server
        .handle_client_first(&client.client_first())
        .expect("client-first");
    client
        .handle_server_first(&server_first)
        .expect("server-first");

    let client_final = client.client_final().expect("client-final");
    let mut expected_cbind = b"p=tls-server-end-point,,".to_vec();
    expected_cbind.extend_from_slice(binding);
    assert!(
        client_final.starts_with(&format!("c={}", base64_encode(&expected_cbind))),
        "client-final must bind the TLS endpoint"
    );

    let server_final = server
        .handle_client_final(&client_final)
        .expect("server-final");
    client
        .verify_server_final(&server_final)
        .expect("signature");
}

#[test]
fn mismatched_channel_binding_is_rejected() {
    let mut server =
        ScramServer::new_with_channel_binding(&verifier(), "srvnonce", Some(b"server binding"))
            .expect("server");
    let mut client = ScramClient::new_with_channel_binding(
        "alice",
        "secret",
        "clinonce",
        Some(b"client binding"),
    )
    .expect("client");
    let server_first = server
        .handle_client_first(&client.client_first())
        .expect("client-first");
    client
        .handle_server_first(&server_first)
        .expect("server-first");
    let client_final = client.client_final().expect("client-final");
    assert!(matches!(
        server.handle_client_final(&client_final),
        Err(CryptoError::InvalidInput(_))
    ));
}

#[test]
fn client_cannot_bind_when_server_has_no_binding() {
    let mut server = ScramServer::new(&verifier(), "srvnonce").expect("server");
    let client =
        ScramClient::new_with_channel_binding("alice", "secret", "clinonce", Some(b"binding"))
            .expect("client");
    assert!(matches!(
        server.handle_client_first(&client.client_first()),
        Err(CryptoError::InvalidInput(_))
    ));
    // The client-first message is still well formed from the client's view.
    assert!(client.client_first_bare().contains("r=clinonce"));
}

#[test]
fn server_with_binding_rejects_y_downgrade_flag() {
    let mut server =
        ScramServer::new_with_channel_binding(&verifier(), "srvnonce", Some(b"binding"))
            .expect("server");
    let client = ScramClient::new("alice", "secret", "clinonce").expect("client");
    let downgraded = format!("y,,{}", client.client_first_bare());
    assert!(matches!(
        server.handle_client_first(&downgraded),
        Err(CryptoError::InvalidInput(_))
    ));
}

#[test]
fn server_with_binding_accepts_client_without_binding() {
    let mut server =
        ScramServer::new_with_channel_binding(&verifier(), "srvnonce", Some(b"binding"))
            .expect("server");
    let mut client = ScramClient::new("alice", "secret", "clinonce").expect("client");
    let server_first = server
        .handle_client_first(&client.client_first())
        .expect("plain client is allowed");
    client
        .handle_server_first(&server_first)
        .expect("server-first");
    let client_final = client.client_final().expect("client-final");
    let server_final = server
        .handle_client_final(&client_final)
        .expect("plain exchange still authenticates");
    client
        .verify_server_final(&server_final)
        .expect("signature");
}

#[test]
fn tls_server_end_point_hashes_the_certificate() {
    let der = certificate_der();
    let binding = tls_server_end_point(&der).expect("binding");
    // The embedded certificate is Ed25519-signed, so the default SHA-256 applies.
    assert_eq!(binding, Sha256::digest(&der));
    assert_eq!(binding.len(), 32);
}

#[test]
fn tls_server_end_point_rejects_malformed_certificate() {
    assert!(tls_server_end_point(b"not a certificate").is_err());
}
