use super::*;

#[test]
fn transport_settings_resolve_provider_profile_from_hint() {
    let transport = AccountTransportSettings {
        provider: ProviderHint::Outlook,
        ..AccountTransportSettings::default()
    };

    assert_eq!(transport.provider_profile().kind(), ProviderKind::Outlook);
}

#[test]
fn oauth_policy_is_available_only_for_supported_provider_profiles() {
    let cases = [
        (ProviderHint::Gmail, ProviderKind::Gmail, true),
        (ProviderHint::Outlook, ProviderKind::Outlook, true),
        (ProviderHint::Generic, ProviderKind::Generic, false),
        (ProviderHint::Icloud, ProviderKind::Icloud, false),
    ];

    for (hint, kind, supported) in cases {
        let profile = ProviderProfile::from_hint(&hint);

        assert_eq!(profile.kind(), kind);
        assert_eq!(profile.oauth().is_supported(), supported);
        assert_eq!(
            profile.oauth().default_mail_transport().is_some(),
            supported
        );
    }
}

#[test]
fn oauth_policy_matches_provider_issuer_rules() {
    let gmail = ProviderProfile::from_kind(ProviderKind::Gmail).oauth();
    let outlook = ProviderProfile::from_kind(ProviderKind::Outlook).oauth();
    let generic = ProviderProfile::from_kind(ProviderKind::Generic).oauth();

    assert!(gmail.openid_issuer_matches("https://accounts.google.com"));
    assert!(gmail.openid_issuer_matches("accounts.google.com"));
    assert!(!gmail.openid_issuer_matches("https://login.microsoftonline.com/tenant/v2.0"));
    assert!(outlook.openid_issuer_matches("https://login.microsoftonline.com/tenant/v2.0"));
    assert!(!outlook.openid_issuer_matches("https://accounts.google.com"));
    assert!(!generic.openid_issuer_matches("https://accounts.google.com"));
}

#[test]
fn oauth_policy_provides_default_mail_endpoints() {
    let gmail = ProviderProfile::from_kind(ProviderKind::Gmail)
        .oauth()
        .default_mail_transport()
        .expect("Gmail OAuth mail transport");
    let outlook = ProviderProfile::from_kind(ProviderKind::Outlook)
        .oauth()
        .default_mail_transport()
        .expect("Outlook OAuth mail transport");

    assert_eq!(gmail.0.host, "imap.gmail.com");
    assert_eq!(gmail.0.security, TransportSecurity::Tls);
    assert_eq!(gmail.1.host, "smtp.gmail.com");
    assert_eq!(gmail.1.security, TransportSecurity::StartTls);
    assert_eq!(outlook.0.host, "outlook.office365.com");
    assert_eq!(outlook.1.host, "smtp.office365.com");
}
