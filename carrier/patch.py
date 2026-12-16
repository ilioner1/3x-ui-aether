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

marker="    #[tokio::test]\n    async fn the_masque_handshakes_send_the_masque_sni_and_keep_the_authority()"
replace("lib",marker,"""    #[tokio::test]
    async fn xui_auto_local_carriers() {
        let _setting = upstream::hold_setting().await;
        let _options = tls::hold_options().await;
        let identity = account::handshake_identity();
        std::env::set_var("XUI_MASQUE_SNI", "chatgpt.com");
        for tcp_only in [false,true] {
            let (addr,reached)=if tcp_only { h2_masque_server().await } else { h3_masque_server().await };
            let _drop_udp=if tcp_only {Some(tokio::net::UdpSocket::bind(addr).await.unwrap())}else{None};
            let mut tried=Vec::new();
            {
                let dial=crate::xui_auto::connect(true,true,std::time::Duration::from_secs(3),|h2,d|{
                    tried.push(h2);
                    establish_masque(&identity,addr,None,h2,carrier_mtu(h2),quic::MAX_DATAGRAM_SIZE,true,d,"auto-test")
                });
                let (name,authority)=tokio::select!{
                    biased;
                    r=reached=>r.unwrap(),
                    _=dial=>panic!("no CONNECT request received"),
                    _=tokio::time::sleep(std::time::Duration::from_secs(10))=>panic!("timeout"),
                };
                assert_eq!(name.as_deref(),Some("chatgpt.com"));
                assert_eq!(authority,if tcp_only {"cloudflareaccess.com:443"}else{"cloudflareaccess.com"});
            }
            assert_eq!(tried,if tcp_only {vec![false,true]}else{vec![false]});
        }
        std::env::remove_var("XUI_MASQUE_SNI");
    }

"""+marker)
replace("lib","let retried = match last_good_peer {","let retried = match if xui_auto::enabled() && forced.is_some() { None } else { last_good_peer } {")
