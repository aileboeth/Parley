//! The fixed proxy changes this process's environment, so it is tested in a binary of its own.

use parley_core::{network, GlobalSettingsUpdate, ParleyConfig, ParleyEngine};

fn set(engine: &ParleyEngine, proxy: &str) -> parley_core::Result<parley_core::SettingsSnapshot> {
    engine.update_settings(GlobalSettingsUpdate { network_proxy: Some(proxy.into()), ..Default::default() })
}

#[test]
fn a_fixed_proxy_reaches_children_survives_a_restart_and_gives_the_old_one_back() {
    std::env::set_var("HTTPS_PROXY", "http://system.example:1");
    std::env::set_var("NO_PROXY", "intranet.example");
    std::env::remove_var("ALL_PROXY");
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let home = tempfile::tempdir().unwrap();
    let engine = ParleyEngine::open(ParleyConfig::new(home.path().to_path_buf())).unwrap();
    assert_eq!(var("HTTPS_PROXY"), "http://system.example:1", "following the system changes nothing");
    assert!(network::child_env().is_empty());

    assert_eq!(set(&engine, "7890").unwrap().network_proxy, "http://127.0.0.1:7890");
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        assert_eq!(var(key), "http://127.0.0.1:7890");
    }
    assert_eq!(var("NO_PROXY"), "127.0.0.1,localhost,::1");
    assert_eq!(network::child_env().len(), 4);

    // A bad value is refused and leaves the good one in force.
    assert!(set(&engine, "socks5://127.0.0.1:1").is_err());
    assert_eq!(var("HTTPS_PROXY"), "http://127.0.0.1:7890");

    // Another port keeps the memory of the system's own values.
    set(&engine, "127.0.0.1:7891").unwrap();
    assert_eq!(ParleyConfig::new(home.path().to_path_buf()).network_proxy, "http://127.0.0.1:7891");

    set(&engine, "").unwrap();
    assert_eq!(var("HTTPS_PROXY"), "http://system.example:1");
    assert_eq!(var("NO_PROXY"), "intranet.example");
    assert!(std::env::var_os("ALL_PROXY").is_none());

    // A saved proxy is in force as soon as the engine opens.
    set(&engine, "7892").unwrap();
    drop(engine);
    network::apply("");
    let _again = ParleyEngine::open(ParleyConfig::new(home.path().to_path_buf())).unwrap();
    assert_eq!(var("HTTPS_PROXY"), "http://127.0.0.1:7892");
}
