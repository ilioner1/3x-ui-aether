//! XUI: one validated carrier, no plaintext or direct alternative.
use std::{future::Future, time::Duration};

pub fn enabled() -> bool {
    std::env::var("XUI_MASQUE_AUTO").as_deref() == Ok("1")
}

pub async fn connect<T, E: std::fmt::Display, F, Fut>(
    auto: bool, configured_h2: bool, timeout: Duration, mut dial: F,
) -> Result<T, E>
where F: FnMut(bool, Duration) -> Fut, Fut: Future<Output=Result<T,E>> {
    if !auto { return dial(configured_h2,timeout).await; }
    let first=timeout.min(Duration::from_secs(8));
    log::info!("[xui-auto] H3 first, deadline {first:?}");
    match dial(false,first).await {
        Ok(hop)=>{log::info!("[xui-auto] H3 validated"); Ok(hop)}
        Err(e)=>{
            log::warn!("[xui-auto] H3 failed: {e}; trying H2");
            let hop=dial(true,timeout).await?;
            log::info!("[xui-auto] H2 validated");
            Ok(hop)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn carrier_selection() {
        for (auto,h2,h3_ok,h2_ok,expected,ok) in [
            (true,true,true,true,vec![false],true),
            (true,false,false,true,vec![false,true],true),
            (true,true,false,false,vec![false,true],false),
            (false,true,true,true,vec![true],true),
            (false,false,false,true,vec![false],false),
        ] {
            let mut attempts=vec![];
            let result=connect(auto,h2,Duration::from_secs(30),|tcp,d|{
                attempts.push(tcp);
                assert_eq!(d.as_secs(),if auto&&!tcp {8} else {30});
                std::future::ready(if if tcp {h2_ok} else {h3_ok} {Ok(())} else {Err("offline")})
            }).await;
            assert_eq!(attempts,expected);
            assert_eq!(result.is_ok(),ok);
        }
    }
    #[test]
    fn sni_is_only_for_masque(){
        std::env::set_var("XUI_MASQUE_SNI","chatgpt.com");
        assert_eq!(crate::quic::masque_sni().unwrap(),"chatgpt.com");
        assert_ne!(crate::quic::default_authority(),"chatgpt.com");
        std::env::set_var("XUI_MASQUE_SNI","bad/name");
        assert!(crate::quic::masque_sni().is_err());
        std::env::remove_var("XUI_MASQUE_SNI");
    }
}
