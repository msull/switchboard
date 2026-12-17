//! Throwaway: copied into `tests/` of a scratch copy of the tree. A host
//! with fakes, the real identity and device files in `SPIKE_DIR`, the key
//! in a plain file there (never the Keychain), serving until `stop` exists.
use std::sync::Arc;
use std::time::Duration;
use switchboard::SwitchboardApp;
use switchboard::adapters::fakes::{self, FakeSecrets};
use switchboard::adapters::remote::RemoteFiles;
use switchboard::app::Services;
use switchboard::core::AppAction;
use switchboard::ports::remote::{RemoteStore, Scope};

#[test]
#[ignore = "spike"]
fn serve() {
    let dir = std::path::PathBuf::from(std::env::var("SPIKE_DIR").unwrap());
    let key_file = dir.join("key.pem");
    let secrets = FakeSecrets::default();
    let before = RemoteFiles::new(dir.clone()).load_identity().unwrap();
    if let (Some(id), Ok(pem)) = (&before, std::fs::read_to_string(&key_file)) {
        secrets.state().insert(id.key_account(), pem);
    }
    let mut app = SwitchboardApp::with_services(Services {
        secrets: Arc::new(secrets.clone()),
        remote: Box::new(RemoteFiles::new(dir.clone())),
        ..fakes::services()
    });
    app.start();
    let id = app.core().identity().unwrap().clone();
    std::fs::write(&key_file, &secrets.state()[&id.key_account()]).unwrap();
    app.set_remote_port_override(Some(std::env::var("SPIKE_PORT").unwrap().parse().unwrap()));
    let addr = app.listen_remote(|| {}).unwrap();
    app.dispatch(AppAction::OpenPairing {
        code: "ABCD2345".into(),
        scope: Scope::Read,
        agent: false,
    });
    let kept = before.as_ref().map(|b| b.spki_sha256 == id.spki_sha256 && b.certificate == id.certificate);
    println!("READY {addr} spki={} identity_unchanged={kept:?}", id.spki_sha256);
    let stop = dir.join("stop");
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while !stop.exists() && std::time::Instant::now() < deadline {
        app.serve_pending();
        std::thread::sleep(Duration::from_millis(2));
    }
    std::fs::remove_file(stop).ok();
}
