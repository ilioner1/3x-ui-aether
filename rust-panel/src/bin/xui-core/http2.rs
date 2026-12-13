use super::*;
use axum::body::Bytes;
use h2::{server::SendResponse, RecvStream, SendStream};
use prost::Message;
use std::future::poll_fn;
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

#[derive(Clone, PartialEq, prost::Message)]
struct Hunk {
    #[prost(bytes = "bytes", repeated, tag = "1")]
    data: Vec<Bytes>,
}

async fn upload(
    mut input: RecvStream,
    mut pipe: WriteHalf<DuplexStream>,
    grpc: bool,
) -> io::Result<()> {
    let mut buffer = bytes::BytesMut::new();
    while let Some(frame) = input.data().await {
        let data = frame.map_err(io::Error::other)?;
        if grpc {
            buffer.extend_from_slice(&data);
            while buffer.len() >= 5 {
                require(buffer[0] == 0)?;
                let length = u32::from_be_bytes(buffer[1..5].try_into().unwrap()) as usize;
                require(length <= 1024 * 1024)?;
                if buffer.len() < length + 5 {
                    break;
                }
                let encoded = buffer.split_to(length + 5).freeze().slice(5..);
                let hunk = Hunk::decode(encoded).map_err(|_| invalid())?;
                for payload in hunk.data {
                    pipe.write_all(&payload).await?;
                }
            }
        } else {
            pipe.write_all(&data).await?;
        }
        input
            .flow_control()
            .release_capacity(data.len())
            .map_err(io::Error::other)?;
    }
    require(buffer.is_empty())?;
    pipe.shutdown().await
}

async fn download(
    mut pipe: ReadHalf<DuplexStream>,
    mut output: SendStream<Bytes>,
    grpc: bool,
) -> io::Result<()> {
    let mut buf = [0; 16384];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let mut bytes = Bytes::copy_from_slice(&buf[..n]);
        if grpc {
            let msg = Hunk { data: vec![bytes] };
            let mut data = vec![0];
            data.extend_from_slice(&(msg.encoded_len() as u32).to_be_bytes());
            msg.encode(&mut data).map_err(io::Error::other)?;
            bytes = Bytes::from(data);
        }
        while !bytes.is_empty() {
            output.reserve_capacity(bytes.len());
            let n = poll_fn(|cx| output.poll_capacity(cx))
                .await
                .ok_or_else(invalid)?
                .map_err(io::Error::other)?;
            if n == 0 {
                continue;
            }
            output
                .send_data(bytes.split_to(n.min(bytes.len())), false)
                .map_err(io::Error::other)?;
        }
    }
    if grpc {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("grpc-status", axum::http::HeaderValue::from_static("0"));
        output.send_trailers(headers).map_err(io::Error::other)
    } else {
        output
            .send_data(Bytes::new(), true)
            .map_err(io::Error::other)
    }
}

async fn serve(
    request: axum::http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    listener: Arc<Listener>,
) -> io::Result<()> {
    let transport = &listener.transport;
    let grpc = transport.grpc.is_some();
    let path = request.uri().path();
    let valid = if let Some(service) = &transport.grpc {
        let content = request
            .headers()
            .get("content-type")
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default();
        content.starts_with("application/grpc")
            && (path == format!("/{service}/Tun") || path == format!("/{service}/TunMulti"))
    } else {
        transport
            .xhttp
            .as_deref()
            .is_some_and(|expected| path.trim_end_matches('/') == expected.trim_end_matches('/'))
    };
    let mut response = axum::http::Response::builder();
    if !valid || request.method() != axum::http::Method::POST {
        respond
            .send_response(response.status(404).body(()).unwrap(), true)
            .map_err(io::Error::other)?;
        return Ok(());
    }
    if grpc {
        response = response.header("content-type", "application/grpc");
    } else {
        response = response
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-store");
    }
    let output = respond
        .send_response(response.body(()).unwrap(), false)
        .map_err(io::Error::other)?;
    let (wire, inner) = tokio::io::duplex(65536);
    let (rx, tx) = tokio::io::split(wire);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let forward = relay(Box::new(inner), &listener, deadline);
    let uplink = upload(request.into_body(), tx, grpc);
    let downlink = download(rx, output, grpc);
    tokio::try_join!(forward, async {
        tokio::select! {
            result=downlink=>result,
            result=async {uplink.await?;std::future::pending::<io::Result<()>>().await}=>result,
        }
    })?;
    Ok(())
}

pub async fn run(
    client: Channel,
    listener: Arc<Listener>,
    deadline: tokio::time::Instant,
) -> io::Result<()> {
    let mut builder = h2::server::Builder::new();
    builder
        .max_concurrent_streams(64)
        .max_header_list_size(16384);
    let mut http = tokio::time::timeout_at(deadline, builder.handshake(client))
        .await?
        .map_err(io::Error::other)?;
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(_)=tasks.join_next(),if !tasks.is_empty()=>{},
            incoming=http.accept()=>{
                let Some(incoming)=incoming else {return Ok(())};
                let (request,mut response)=incoming.map_err(io::Error::other)?;
                let Ok(slot)=listener.stream_limit.clone().try_acquire_owned() else {
                    response.send_reset(h2::Reason::REFUSED_STREAM);
                    continue
                };
                let shared=listener.clone();
                tasks.spawn(async move {
                    let _slot=slot;
                    if let Err(e)=serve(request,response,shared).await {
                        if std::env::var_os("XUI_DIAGNOSTIC").is_some(){eprintln!("H2 stream: {:?}",e.kind());}
                    }
                });
            }
        }
    }
}
