use kime_engine_core::{IconColor, RawConfig};

#[test]
fn check_default_config() {
    assert_eq!(
        serde_yaml::to_string(&RawConfig::default()).unwrap(),
        include_str!("../../../../res/default_config.yaml")
    );
}

#[test]
fn indicator_icon_color_defaults_to_auto_and_parses_explicit_values() {
    let omitted: RawConfig = serde_yaml::from_str("").unwrap();
    assert_eq!(omitted.indicator.icon_color, IconColor::Auto);

    let empty: RawConfig = serde_yaml::from_str("indicator: {}").unwrap();
    assert_eq!(empty.indicator.icon_color, IconColor::Auto);

    let auto: RawConfig = serde_yaml::from_str("indicator:\n  icon_color: Auto\n").unwrap();
    assert_eq!(auto.indicator.icon_color, IconColor::Auto);

    let black: RawConfig = serde_yaml::from_str("indicator:\n  icon_color: Black\n").unwrap();
    assert_eq!(black.indicator.icon_color, IconColor::Black);

    let white: RawConfig = serde_yaml::from_str("indicator:\n  icon_color: White\n").unwrap();
    assert_eq!(white.indicator.icon_color, IconColor::White);
}
