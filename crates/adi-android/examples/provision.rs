//! Device-only provisioning and state restoration check.
use adi_android::{Libraries, Runtime};
use anisette::{protocol::Identifier, provisioning::Exchange};
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("provide explicit library directory; contacts Apple")?;
    let libraries = Libraries::open(std::path::Path::new(&path))?;
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| "random source failed")?;
    let identifier = Identifier::from_bytes(id);
    let mut runtime = Runtime::new(&libraries, identifier.clone(), None)?;
    let (exchange, spim) = Exchange::start(id, adi_android::PROFILE)?;
    let (cpim, session) = runtime.start_provisioning(&spim)?;
    let routing = anisette::finish_exchange!(runtime, session, exchange.finish(&cpim))?;
    assert!(runtime.is_machine_provisioned()?);
    println!(
        "Android routing from standard ptm/tk matches Apple: {}",
        runtime.routing()? == routing
    );
    runtime.set_routing(routing)?;
    assert!(runtime.routing()? == routing);
    let (mid, otp) = runtime.request_otp()?;
    assert!(!mid.is_empty() && !otp.is_empty());
    let state = runtime.export_state()?;
    for _ in 0..2 {
        let mut restored = Runtime::new(&libraries, identifier.clone(), Some(&state))?;
        assert!(restored.is_machine_provisioned()?);
        assert!(restored.routing()? == routing);
        for _ in 0..5 {
            let (next_mid, next_otp) = restored.request_otp()?;
            assert!(next_mid == mid && !next_otp.is_empty());
        }
    }
    println!(
        "Android provisioning/OTP/two repeated restores passed; routing matches Dadoum: {}; no secrets persisted; no account login tested",
        routing == 17106176
    );
    Ok(())
}
