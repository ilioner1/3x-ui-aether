//! Server-rendered owner console. All mutations use the same session and CSRF checks as the JSON API.
use super::*;
use maud::{html, Markup, DOCTYPE};

fn hidden(key: &str, value: &str) -> Markup {
    html! {input type="hidden" name=(key) value=(value);}
}
fn layout(title: &str, content: Markup) -> Html<String> {
    Html(
        html! {
            (DOCTYPE)
            html lang="fa" dir="rtl" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width,initial-scale=1";
                    title { (title) " | 3x-ui" }
                    style { (maud::PreEscaped(include_str!("native.css"))) }
                }
                body {main { (content) } }
            }
        }
        .into_string(),
    )
}

pub(super) fn sign_in(base: &str, csrf: &str, failed: bool) -> Html<String> {
    layout(
        "ورود",
        html! {
            section.login {
                h1 {"ورود به پنل"}
                @if failed {p role="alert" {"اطلاعات ورود را بررسی کن."}}
                form method="post" action=(format!("{base}native/login")) {
                    (hidden("csrf",csrf))
                    label {"نام کاربری" input required name="username" autocomplete="username" dir="ltr";}
                    label {"رمز عبور" input required name="password" type="password" autocomplete="current-password" dir="ltr";}
                    label {"کد دومرحله‌ای، در صورت فعال بودن" input name="otp" inputmode="numeric" autocomplete="one-time-code" dir="ltr";}
                    button {"ورود"}
                }
            }
        },
    )
}

fn csrf_headers(mut headers: HeaderMap, csrf: &str) -> HttpResult<HeaderMap> {
    headers.insert(
        "x-csrf-token",
        HeaderValue::from_str(csrf).map_err(internal)?,
    );
    Ok(headers)
}
#[derive(Deserialize)]
pub(super) struct Login {
    csrf: String,
    username: String,
    password: String,
    #[serde(default)]
    otp: String,
}
pub(super) async fn authenticate_form(
    State(state): State<Preview>,
    headers: HeaderMap,
    Form(input): Form<Login>,
) -> HttpResult<Response> {
    let credentials = Credentials {
        username: input.username,
        password: input.password,
        two_factor_code: input.otp,
    };
    let result = login(
        State(state.clone()),
        csrf_headers(headers, &input.csrf)?,
        Json(credentials),
    )
    .await?;
    if let Some(session) = result.headers().get(header::SET_COOKIE) {
        let mut redirect = Redirect::to(&format!("{}panel/", state.base)).into_response();
        redirect
            .headers_mut()
            .insert(header::SET_COOKIE, session.clone());
        Ok(redirect)
    } else {
        response(&state, sign_in(&state.base, &input.csrf, true), None)
    }
}

struct Inbound {
    id: i64,
    tag: String,
    protocol: String,
    port: i64,
    enabled: bool,
}
fn inventory(db: &Connection) -> HttpResult<Vec<Inbound>> {
    let mut stmt = db
        .prepare(
            "SELECT id,tag,protocol,port,enable FROM inbounds WHERE node_id IS NULL ORDER BY id",
        )
        .map_err(internal)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Inbound {
                id: r.get(0)?,
                tag: r.get(1)?,
                protocol: r.get(2)?,
                port: r.get(3)?,
                enabled: r.get(4)?,
            })
        })
        .map_err(internal)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(internal)
}

pub(super) async fn dashboard(state: Preview, csrf: &str) -> HttpResult<Html<String>> {
    let action = format!("{}native/manage", state.base);
    let (clients, inbounds, template, url) = snapshot_db(state, false, |db| {
        let clients = crate::clients::list(db, unix_time_millis()?).map_err(internal)?;
        let template = setting(db, "xrayTemplateConfig")
            .map_err(internal)?
            .unwrap_or_else(|| {
                include_str!("../../../internal/web/service/config.json").to_owned()
            });
        let url = setting(db, "xrayOutboundTestUrl")
            .map_err(internal)?
            .unwrap_or_default();
        Ok((clients, inventory(db)?, template, url))
    })
    .await?;
    let token = hidden("csrf", csrf);
    Ok(layout(
        "مدیریت",
        html! {
            header {
                h1 {"مدیریت سرور"}
                nav {a href="#clients" {"مشتری‌ها"} a href="#inbounds" {"ورودی‌ها"} a href="#routing" {"مسیریابی"}}
                form method="post" action=(action) {(token) button.secondary name="op" value="logout" {"خروج"}}
            }
            section #clients {
                h2 {"مشتری‌ها (" (clients.len()) ")"}
                details {
                    summary {"افزودن مشتری"}
                    form method="post" action=(action) {
                        (token)
                        label {"شناسه" input name="email" dir="ltr" required;}
                        label {"سقف مصرف به بایت، صفر برای نامحدود" input type="number" name="limit" min="0" value="0" required;}
                        label {"ورودی" select name="inbound" required {
                            @for item in &inbounds {
                                @if item.enabled { option value=(item.id) {(item.tag)} }
                            }
                        }}
                        label {"جریان VLESS" select name="flow" {
                            option value="" {"عادی"}
                            option value="xtls-rprx-vision" {"Vision · TCP + REALITY / TLS"}
                        }}
                        button name="op" value="create" {"ساخت مشتری"}
                    }
                }
                @for item in &clients {
                    @let email=item["email"].as_str().unwrap_or_default();
                    @let active=item["enable"].as_bool().unwrap_or(false);
                    @let used=item["traffic"]["up"].as_i64().unwrap_or(0).saturating_add(item["traffic"]["down"].as_i64().unwrap_or(0));
                    @let limit=item["totalGB"].as_i64().unwrap_or(0);
                    details {
                        summary {
                            bdi {(email)} " · " @if active {"فعال"} @else {"غیرفعال"}
                            span {"مصرف " (used) " بایت" @if limit>0 {" از " (limit)}}
                        }
                        p {"شناسه اشتراک " bdi {(item["subId"].as_str().unwrap_or_default())}}
                        form method="post" action=(action) {
                            (token) (hidden("email",email))
                            label {"سقف به بایت" input type="number" name="limit" min="0" value=(limit) required;}
                            button name="op" value="quota" {"ذخیره سقف"}
                            @if active {button.secondary name="op" value="disable" {"غیرفعال کردن"}}
                            @else {button name="op" value="enable" {"فعال کردن"}}
                        }
                        form method="post" action=(action){
                            (token) (hidden("email",email))
                            label {"برای حذف، شناسه را وارد کن" input name="confirm" dir="ltr" required;}
                            button.danger name="op" value="delete" {"حذف مشتری"}
                        }
                    }
                }
            }
            section #inbounds {
                h2 {"ورودی‌ها"}
                @for item in &inbounds {
                    p {bdi {(item.tag)} " · " (item.protocol) " · " (item.port) " · " @if item.enabled {"فعال"} @else {"غیرفعال"}}
                }
                details {
                    summary {"ساخت ورودی"}
                    form method="post" action=(action) {
                        (token)
                        label {"نام" input name="tag" required dir="ltr";}
                        label {"پورت" input type="number" min="1" max="65535" name="port" required;}
                        label {"پروتکل" select name="protocol" {option {"vless"} option {"vmess"} option {"trojan"} option {"shadowsocks"}}}
                        label {"آدرس شنود" input dir="ltr" name="listen" required value="127.0.0.1";}
                        label {"روش انتقال" select name="preset" {
                            option value="" {"تنظیمات JSON"}
                            option value="h2" {"XHTTP · TLS / H2"}
                            option value="h3" {"XHTTP · QUIC / H3 + H2"}
                        }}
                        details {
                            summary {"تنظیمات XHTTP"}
                            p {"برای VLESS یا Trojan مسیر گواهی و کلید روی سرور را وارد کنید. برای H3 پورت انتخابی باید روی UDP و TCP در دسترس باشد."}
                            label {"حالت" select name="xmode" {
                                @for mode in ["auto","packet-up","stream-up","stream-one"] {option value=(mode) {(mode)}}
                            }}
                            label {"مسیر" input name="xpath" dir="ltr" value="/stream";}
                            label {"Host اختیاری" input name="xhost" dir="ltr";}
                            label {"فایل گواهی" input name="certfile" dir="ltr" placeholder="/path/fullchain.pem";}
                            label {"فایل کلید" input name="keyfile" dir="ltr" placeholder="/path/privkey.pem";}
                            p {"XUDP برای VLESS بدون Flow به‌صورت خودکار تشخیص داده می‌شود. خروجی SOCKS باید UDP را پشتیبانی کند."}
                        }
                        label {"تنظیمات انتقال"  textarea dir="ltr" name="stream" rows="5" required {r#"{"network":"tcp","security":"none"}"#}}
                        button name="op" value="inbound" {"ذخیره ورودی"}
                    }
                }
            }
            section #routing {
                h2 {"خروجی‌ها و مسیریابی"}
                form method="post" action=(action) {
                    (token)
                    label {"ورودی بدون مسیر اختصاصی" select name="inbound" required {
                        @for item in &inbounds { @if item.enabled {
                            option value=(item.id) {(item.tag)}
                        }}
                    }}
                    label {"نام خروجی جدید" input name="tag" required maxlength="96" dir="ltr";}
                    label {"لینک Aether" input type="password" autocomplete="off" name="uri" required placeholder="aether://" dir="ltr";}
                    button name="op" value="aether" {"ذخیره خروجی و مسیر"}
                }
                form method="post" action=(action) {
                    (token)
                    label {"قالب هسته" textarea dir="ltr" name="template" rows="18" spellcheck="false" {(template)}}
                    label {"آدرس بررسی خروجی" input dir="ltr" name="url" value=(url);}
                    button name="op" value="routing" {"اعتبارسنجی و ذخیره"}
                }
            }
        },
    ))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Action {
    op: String,
    csrf: String,
    email: String,
    inbound: i64,
    limit: i64,
    confirm: String,
    template: String,
    url: String,
    tag: String,
    protocol: String,
    listen: String,
    port: u16,
    stream: String,
    preset: String,
    xmode: String,
    xpath: String,
    xhost: String,
    certfile: String,
    keyfile: String,
    uri: String,
    flow: String,
}
fn stream_config(input:&Action)->HttpResult<String>{
    let bad=StatusCode::UNPROCESSABLE_ENTITY;
    let alpn=match input.preset.as_str(){
        ""=>return Ok(input.stream.clone()),
        "h2"=>vec!["h2"],
        "h3"=>vec!["h3","h2"],
        _=>return Err(bad),
    };
    if !matches!(input.protocol.as_str(),"vless"|"trojan")
        || !matches!(input.xmode.as_str(),"auto"|"packet-up"|"stream-up"|"stream-one")
        || !input.xpath.starts_with('/') || input.xpath.contains(['?','#'])
        || !Path::new(&input.certfile).is_absolute() || !Path::new(&input.keyfile).is_absolute()
        || (!input.stream.trim().is_empty() && serde_json::from_str::<serde_json::Value>(&input.stream).map_err(|_|bad)?!=json!({"network":"tcp","security":"none"})){
        return Err(bad);
    }
    Ok(json!({"network":"xhttp","security":"tls",
        "xhttpSettings":{"mode":input.xmode,"host":input.xhost.trim(),"path":input.xpath},
        "tlsSettings":{"alpn":alpn,"certificates":[{"certificateFile":input.certfile,"keyFile":input.keyfile}]}
    }).to_string())
}
#[test]
fn xhttp_preset_keeps_custom_configs_separate(){
    let mut a=Action{protocol:"vless".into(),preset:"h3".into(),xmode:"packet-up".into(),xpath:"/path".into(),
        certfile:"/cert.pem".into(),keyfile:"/key.pem".into(),..Default::default()};
    let v:serde_json::Value=serde_json::from_str(&stream_config(&a).unwrap()).unwrap();
    assert_eq!(v["tlsSettings"]["alpn"],json!(["h3","h2"]));
    assert_eq!(v["xhttpSettings"]["mode"],"packet-up");
    a.stream=r#"{"network":"ws"}"#.into();
    assert!(stream_config(&a).is_err());
    a.preset.clear();
    assert_eq!(stream_config(&a).unwrap(),a.stream);
}
fn add_inbound(db: &mut Connection, core: &Path, input: Action, owner: i64) -> HttpResult<()> {
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    if !matches!(input.protocol.as_str(), "vless" | "vmess" | "trojan" | "shadowsocks")
        || input.tag.trim().is_empty()
        || input.tag.len() > 128
        || input.port == 0
        || input.listen.parse::<std::net::IpAddr>().is_err()
    {
        return Err(invalid);
    }
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(internal)?;
    let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM inbounds WHERE tag=?1 OR (port=?2 AND enable=1 AND node_id IS NULL))",
        (&input.tag,input.port),|r|r.get(0)).map_err(internal)?;
    if exists {
        return Err(StatusCode::CONFLICT);
    }
    let stream=stream_config(&input)?;
    let settings = if input.protocol == "vless" {
        json!({"decryption":"none","clients":[]})
    } else if input.protocol == "shadowsocks" {
        json!({"method":"chacha20-ietf-poly1305","network":"tcp","clients":[]})
    } else {
        json!({"clients":[]})
    };
    tx.execute("INSERT INTO inbounds (user_id,remark,tag,port,listen,protocol,enable,settings,stream_settings,sniffing,up,down,total,expiry_time)
        VALUES (?1,?2,?2,?3,?4,?5,1,?6,?7,'{}',0,0,0,0)",
        rusqlite::params![owner,input.tag,input.port,input.listen,input.protocol,settings.to_string(),stream]).map_err(internal)?;
    crate::client_write::check_config(&tx, core)?;
    tx.commit().map_err(internal)
}

pub(super) async fn manage(
    State(state): State<Preview>,
    headers: HeaderMap,
    Form(input): Form<Action>,
) -> HttpResult<Response> {
    let headers = csrf_headers(headers, &input.csrf)?;
    require_owner(&state, &headers, true).await?;
    let session = check_csrf(&state, &headers)?;
    if input.op == "logout" {
        let result = logout(State(state.clone()), headers).await?;
        let mut redirect = Redirect::to(&state.base).into_response();
        if let Some(cookie) = result.headers().get(header::SET_COOKIE) {
            redirect
                .headers_mut()
                .insert(header::SET_COOKIE, cookie.clone());
        }
        return Ok(redirect);
    }
    let owner = state
        .sessions
        .lock()
        .map_err(internal)?
        .get(&session)
        .and_then(|s| s.owner)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .0;
    let core = state
        .xray_binary
        .clone()
        .ok_or(StatusCode::NOT_IMPLEMENTED)?;
    let result=snapshot_db(state.clone(),true,move|db|{
        let invalid=StatusCode::UNPROCESSABLE_ENTITY;
        match input.op.as_str(){
            "aether"=>add_aether(db,&core,input),
            "routing"=>save_xray_settings(db,&core,XraySettingsForm{xray_setting:input.template,outbound_test_url:input.url}),
            "inbound"=>add_inbound(db,&core,input,owner),
            "create"=>{
                let client=serde_json::from_value(json!({"client":{"email":input.email,"totalGB":input.limit,"flow":input.flow},"inboundIds":[input.inbound]})).map_err(|_|invalid)?;
                crate::client_write::create(db,&core,client,unix_time_millis()?)
            }
            "enable"|"disable"|"quota"=>{
                let fields=if input.op=="quota" {json!({"totalGB":input.limit})}else{json!({"enable":input.op=="enable"})};
                let edit=serde_json::from_value(fields).map_err(|_|invalid)?;
                crate::client_write::edit(db,&core,&input.email,edit,unix_time_millis()?)
            }
            "delete" if !input.email.is_empty() && input.confirm==input.email=>crate::client_write::delete(db,&core,&input.email,false),
            _=>Err(invalid),
        }
    }).await;
    let panel = format!("{}panel/", state.base);
    if let Err(status) = result {
        let message = match status {
            StatusCode::CONFLICT => "نام یا پورت قبلاً استفاده شده است.",
            StatusCode::UNPROCESSABLE_ENTITY => "مقادیر یا تنظیمات هسته را بررسی کن.",
            _ => "ذخیره انجام نشد. گزارش سرویس را بررسی کن.",
        };
        return response(
            &state,
            (
                status,
                layout(
                    "خطا",
                    html! {section{p{(message)}a href=(panel){"بازگشت به پنل"}}},
                ),
            ),
            None,
        );
    }
    Ok(Redirect::to(&panel).into_response())
}

fn add_aether(db:&mut Connection,core:&Path,input:Action)->HttpResult<()> {
    let bad=StatusCode::UNPROCESSABLE_ENTITY;
    let tag=input.tag.trim();
    let uri=input.uri.trim();
    if tag.is_empty()||tag.len()>96||!tag.bytes().all(|c|c.is_ascii_alphanumeric()||b"-_.".contains(&c))
        ||!uri.starts_with("aether://")||uri.len()>4096{return Err(bad);}
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(internal)?;
    let source=inventory(&tx)?.into_iter().find(|i|i.enabled && i.id==input.inbound).ok_or(bad)?.tag;
    let raw=setting(&tx,"xrayTemplateConfig").map_err(internal)?
        .unwrap_or_else(||include_str!("../../../internal/web/service/config.json").to_owned());
    let mut config=crate::xray_settings::parse_template(&raw).map_err(|_|bad)?;
    let exits=config["outbounds"].as_array_mut().ok_or(bad)?;
    if exits.is_empty() || exits.iter().any(|o|o["tag"]==tag){return Err(StatusCode::CONFLICT);}
    exits.push(json!({"protocol":"aether","tag":tag,"settings":{"uri":uri}}));
    let rules=config["routing"]["rules"].as_array_mut().ok_or(bad)?;
    if rules.iter().any(|r|r["inboundTag"].as_array().is_some_and(|a|a.iter().any(|v|v==source.as_str()))){
        return Err(StatusCode::CONFLICT);
    }
    rules.push(json!({"type":"field","inboundTag":[source],"outboundTag":tag}));
    let raw=config.to_string();
    if tx.execute("UPDATE settings SET value=?1 WHERE id=(SELECT id FROM settings WHERE key='xrayTemplateConfig' ORDER BY id LIMIT 1)",[&raw]).map_err(internal)?==0{
        tx.execute("INSERT INTO settings(key,value) VALUES('xrayTemplateConfig',?1)",[&raw]).map_err(internal)?;
    }
    crate::client_write::check_config(&tx,core)?;
    tx.commit().map_err(internal)
}
