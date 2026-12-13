use super::*;
use serde_json::json;

// Match only the stock local control block. Native management uses the panel
// database and supervisor instead of opening a second gRPC administration port.
pub fn native_template(config: &mut Value) -> io::Result<Option<SocketAddr>> {
    if config.get("api").is_none() {
        return Ok(None);
    }
    let default: Value =
        serde_json::from_str(include_str!("../../../../internal/web/service/config.json"))
            .map_err(|_| invalid())?;
    require(config["api"] == default["api"] && config["stats"] == default["stats"])?;
    let mut policy = default["policy"].clone();
    policy["levels"]["0"]["statsUserOnline"] = true.into();
    require(config["policy"] == default["policy"] || config["policy"] == policy)?;
    require(config["metrics"] == default["metrics"])?;
    let metrics: SocketAddr = string(&config["metrics"]["listen"])?
        .parse()
        .map_err(|_| invalid())?;
    require(metrics.ip().is_loopback())?;
    let inbounds = config["inbounds"].as_array_mut().ok_or_else(invalid)?;
    let index = inbounds
        .iter()
        .position(|i| i == &default["inbounds"][0])
        .ok_or_else(invalid)?;
    inbounds.remove(index);
    let rules = config["routing"]["rules"]
        .as_array_mut()
        .ok_or_else(invalid)?;
    require(rules.first() == Some(&default["routing"]["rules"][0]))?;
    rules.remove(0);
    let root = config.as_object_mut().ok_or_else(invalid)?;
    for key in ["api", "policy", "stats", "metrics"] {
        root.remove(key);
    }
    Ok(Some(metrics))
}

pub fn final_rules(v: &Value) -> bool {
    *v == json!({"finalRules":[{"action":"block","ip":["geoip:private"]},{"action":"allow"}]})
}

pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && matches!(b, 18 | 19)))
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return public(IpAddr::V4(v4));
            }
            let segments = v.segments();
            (segments[0] & 0xe000) == 0x2000 && !(segments[0] == 0x2001 && segments[1] == 0xdb8)
        }
    }
}

pub async fn direct(dest: &Target) -> io::Result<TcpStream> {
    let addresses: Vec<_> = tokio::net::lookup_host((dest.host.as_str(), dest.port))
        .await?
        .filter(|a| public(a.ip()))
        .collect();
    require(!addresses.is_empty())?;
    TcpStream::connect(addresses.as_slice()).await
}

pub async fn metrics(bind: TcpListener, slots: Arc<Semaphore>) -> io::Result<()> {
    let app = axum::Router::new().route(
        "/debug/vars",
        axum::routing::get(move || async move {
            axum::Json(
                json!({"core":"xui-core","activeConnections":2048-slots.available_permits()}),
            )
        }),
    );
    axum::serve(bind, app).await
}

#[test]
fn local_and_mapped_addresses_are_filtered() {
    for ip in [
        "127.0.0.1",
        "100.64.0.1",
        "10.2.3.4",
        "::1",
        "::ffff:127.0.0.1",
        "fd00::1",
        "169.254.169.254",
    ] {
        assert!(!public(ip.parse().unwrap()));
    }
    assert!(public("1.1.1.1".parse().unwrap()));
}
