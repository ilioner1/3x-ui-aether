from pathlib import Path
from shutil import copyfile

def replace(path,old,new):
    p=Path("src",path+".rs")
    t=p.read_text()
    assert t.count(old)==1, old
    p.write_text(t.replace(old,new))

copyfile(Path(__file__).with_name("xui_auto.rs"),"src/xui_auto.rs")
replace("quic",'masque_sni_of(&std::env::var("AETHER_MASQUE_SNI").unwrap_or_default())',
    'masque_sni_of(&std::env::var("XUI_MASQUE_SNI").or_else(|_| std::env::var("AETHER_MASQUE_SNI")).unwrap_or_default())')
replace("lib","fn masque_tunnel_mtu() -> usize {","""mod xui_auto;

fn masque_tunnel_mtu() -> usize {
    carrier_mtu(masque_h2::enabled())
}
fn carrier_mtu(h2: bool) -> usize {""")
replace("lib","if masque_h2::enabled() {\n        H2_TUNNEL_MTU","if h2 {\n        H2_TUNNEL_MTU")
src=Path("src/lib.rs").read_text()
i=src.index("    let h2 =",src.index("async fn run_masque_tunnel("))
j=src.index("    let policy =",i)
replace("lib",src[i:j],"""    let mut hop = xui_auto::connect(
        xui_auto::enabled(), masque_h2::enabled(), masque_startup_timeout(),
        |h2, deadline| {
            let dial = if h2 { masque_h2::h2_peer(peer) } else { peer };
            establish_masque(identity, dial, ech.clone(), h2, carrier_mtu(h2),
                quic::MAX_DATAGRAM_SIZE, true, deadline, "masque")
        },
    ).await?;

""")
