//! Prepare two disposable identities on loopback, without altering an existing roster.
use std::{env, error::Error, path::Path};
use unbezel_proto::{DeviceCapabilities, DeviceInfo, DeviceRole, DisplaySpec, Platform};
use unbezel_runtime::personal::PersonalSpace;
use unbezel_transport::{NodeIdentity, PersonalLink, QuicConfig, QuicNode, TrustStore};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn endpoint(
    root: &Path,
    name: &str,
    platform: Platform,
) -> Result<(DeviceInfo, PersonalSpace, QuicNode)> {
    if !name.starts_with("verify-") || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("expected a disposable verify-* name".into());
    }
    let dir = root.join(name);
    std::fs::create_dir(&dir)?;
    let id = NodeIdentity::load_or_create(&dir.join("identity.json"), name)?;
    let info = DeviceInfo::new(
        name.into(),
        name,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    );
    let space = PersonalSpace::open(dir.join("personal-space-v1.json"), id.clone())?;
    let node = QuicNode::bind(
        "127.0.0.1:0".parse()?,
        info.clone(),
        id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::app_listener(),
    )?;
    Ok((info, space, node))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let [root, mac, win] = args.as_slice() else {
        return Err("usage: verify_pair <new-root-parent> <verify-mac> <verify-win>".into());
    };
    let (a, ma, na) = endpoint(Path::new(root), mac, Platform::MacOs)?;
    let (b, mb, nb) = endpoint(Path::new(root), win, Platform::Windows)?;
    let (sa, sb) = tokio::join!(
        na.connect_personal(nb.local_addr()?, PersonalLink::Pair),
        nb.accept()
    );
    let sa = sa?;
    let sb = sb?.ok_or("listener closed")?;
    tokio::try_join!(ma.admit(&sa, &a), mb.admit(&sb, &b))?;
    Ok(())
}
