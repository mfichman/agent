use super::*;

#[test]
fn pairing_link_round_trips_and_requires_secure_urls() -> Result<()> {
    let identity = Identity::generate("wss://agent.example:8443/rpc")?;
    let link = identity.pairing_link("https://agent.example:8443/")?;
    let (origin, fragment) = link.split_once('#').unwrap();
    assert_eq!(origin, "https://agent.example:8443/");
    let parsed = Identity::parse(&link)?;
    assert_eq!((parsed.device, parsed.key), (identity.device.clone(), identity.key.clone()));
    assert_eq!(Identity::parse(&format!("#{fragment}"))?.address, identity.address);
    assert!(identity.pairing_link("http://agent.example/").is_err());
    assert!(Identity::generate("ws://agent.example/rpc").is_err());
    Ok(())
}

#[test]
fn only_the_exact_key_matches() -> Result<()> {
    let identity = Identity::generate("wss://agent.example/rpc")?;
    let key = identity.key_bytes();
    assert!(key_matches(&key, &identity.key));
    let other = Identity::generate("wss://agent.example/rpc")?;
    assert!(!key_matches(&key, &other.key));
    assert!(!key_matches(&key, &identity.key[1..]));
    assert!(!key_matches(&key, ""));
    Ok(())
}
