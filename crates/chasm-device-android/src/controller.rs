//! EmulatorController over prior-knowledge h2c. One driver thread per
//! connection multiplexes input, clipboard and screenshot requests.
//! Poll calls with futures_lite::future::block_on or an async executor.

use std::marker::PhantomData;
use std::net::{Ipv4Addr, TcpStream};

use anyhow::{Context, Result, ensure};
use async_io::Async;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use h2::{RecvStream, client};
use http::{HeaderMap, HeaderValue, Request};
use prost::Message;
use tokio_util::compat::FuturesAsyncReadCompatExt;

use crate::host::Discovery;
use crate::proto::*;

const MAX_MESSAGE: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct Controller {
    sender: client::SendRequest<Bytes>,
    authorization: HeaderValue,
    port: u16,
}

impl Controller {
    /// Connect only after validating the discovery record against the launch.
    pub async fn connect(record: &Discovery) -> Result<Self> {
        let port = record.grpc_port;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", record.token))?;
        authorization.set_sensitive(true);
        let socket = Async::<TcpStream>::connect((Ipv4Addr::LOCALHOST, port)).await?;
        socket.get_ref().set_nodelay(true)?;
        let (sender, connection) = client::Builder::new()
            .initial_window_size(MAX_MESSAGE as u32)
            .initial_connection_window_size(MAX_MESSAGE as u32)
            .handshake(socket.compat())
            .await?;
        std::thread::Builder::new()
            .name("emulator-h2".into())
            .spawn(move || {
                // Connection failures also reach the request and response handles.
                let _ = async_io::block_on(connection);
            })?;
        Ok(Self {
            sender,
            authorization,
            port,
        })
    }

    async fn stream<T>(&self, method: &str, message: impl Message) -> Result<Responses<T>> {
        let request = Request::post(format!(
            "http://127.0.0.1:{}/android.emulation.control.EmulatorController/{method}",
            self.port
        ))
        .version(http::Version::HTTP_2)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("authorization", self.authorization.clone())
        .body(())?;
        let (response, mut send) = self
            .sender
            .clone()
            .ready()
            .await?
            .send_request(request, false)?;
        send.send_data(frame(message)?, true)?;
        let response = response.await?;
        ensure!(
            response.status() == 200,
            "emulator HTTP status {}",
            response.status()
        );
        let trailers_only = response.headers().contains_key("grpc-status");
        if trailers_only {
            check_status(response.headers())?;
        }
        Ok(Responses {
            body: response.into_body(),
            buffer: BytesMut::new(),
            ended: trailers_only,
            marker: PhantomData,
        })
    }

    async fn unary<T: Message + Default>(&self, method: &str, message: impl Message) -> Result<T> {
        let mut responses = self.stream(method, message).await?;
        let result = responses.next().await?.context("missing gRPC response")?;
        ensure!(responses.next().await?.is_none(), "extra unary response");
        Ok(result)
    }

    pub async fn get_status(&self) -> Result<EmulatorStatus> {
        self.unary("getStatus", ()).await
    }
    pub async fn get_display_configurations(&self) -> Result<DisplayConfigurations> {
        self.unary("getDisplayConfigurations", ()).await
    }
    pub async fn get_physical_model(
        &self,
        request: PhysicalModelValue,
    ) -> Result<PhysicalModelValue> {
        self.unary("getPhysicalModel", request).await
    }
    pub async fn set_physical_model(&self, request: PhysicalModelValue) -> Result<()> {
        self.unary("setPhysicalModel", request).await
    }
    pub async fn get_screenshot(&self, request: ImageFormat) -> Result<Image> {
        self.unary("getScreenshot", request).await
    }
    pub async fn stream_screenshot(&self, request: ImageFormat) -> Result<Responses<Image>> {
        self.stream("streamScreenshot", request).await
    }
    pub async fn send_touch(&self, request: TouchEvent) -> Result<()> {
        self.unary("sendTouch", request).await
    }
    pub async fn send_key(&self, request: KeyboardEvent) -> Result<()> {
        self.unary("sendKey", request).await
    }
    pub async fn get_clipboard(&self) -> Result<ClipData> {
        self.unary("getClipboard", ()).await
    }
    pub async fn set_clipboard(&self, request: ClipData) -> Result<()> {
        self.unary("setClipboard", request).await
    }
    pub async fn stream_clipboard(&self) -> Result<Responses<ClipData>> {
        self.stream("streamClipboard", ()).await
    }
    pub async fn set_vm_state(&self, request: VmRunState) -> Result<()> {
        self.unary("setVmState", request).await
    }
}

fn check_status(headers: &HeaderMap) -> Result<()> {
    // The emulator can echo invalid bearer credentials in grpc-message.
    let code = headers
        .get("grpc-status")
        .context("missing gRPC status")?
        .to_str()?
        .parse::<u32>()?;
    ensure!(code == 0, "emulator gRPC status {code}");
    Ok(())
}

pub struct Responses<T> {
    body: RecvStream,
    buffer: BytesMut,
    ended: bool,
    marker: PhantomData<T>,
}

impl<T: Message + Default> Responses<T> {
    pub async fn next(&mut self) -> Result<Option<T>> {
        while !self.ended {
            if let Some(message) = decode(&mut self.buffer)? {
                return Ok(Some(message));
            }
            if let Some(data) = self.body.data().await {
                let data = data?;
                self.buffer.extend_from_slice(&data);
                self.body.flow_control().release_capacity(data.len())?;
            } else {
                self.ended = true;
                let trailers = self
                    .body
                    .trailers()
                    .await?
                    .context("missing gRPC trailers")?;
                check_status(&trailers)?;
                ensure!(self.buffer.is_empty(), "truncated gRPC message");
            }
        }
        Ok(None)
    }
}

fn frame(message: impl Message) -> Result<Bytes> {
    let len = message.encoded_len();
    let mut buffer = BytesMut::with_capacity(5 + len);
    buffer.put_u8(0);
    buffer.put_u32(len.try_into()?);
    message.encode(&mut buffer)?;
    Ok(buffer.freeze())
}

/// HTTP/2 DATA boundaries need not coincide with gRPC messages.
fn decode<T: Message + Default>(buffer: &mut BytesMut) -> Result<Option<T>> {
    if buffer.len() < 5 {
        return Ok(None);
    }
    ensure!(buffer[0] == 0, "compressed gRPC response");
    let len = (&buffer[1..]).get_u32() as usize;
    ensure!(len <= MAX_MESSAGE, "oversized gRPC message");
    if buffer.len() < 5 + len {
        return Ok(None);
    }
    buffer.advance(5);
    Ok(Some(T::decode(buffer.split_to(len).freeze())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_h2_screenshot() {
        async_io::block_on(async {
            let listener = Async::<std::net::TcpListener>::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let record = Discovery {
                avd_name: "a".into(),
                avd_id: "a".into(),
                avd_dir: "/avds/a.avd".into(),
                console_port: 5580,
                adb_port: 5581,
                grpc_port: listener.get_ref().local_addr().unwrap().port(),
                token: "YQ==".into(),
            };
            let server = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut conn = h2::server::handshake(socket.compat()).await.unwrap();
                let (request, mut respond) = conn.accept().await.unwrap().unwrap();
                assert_eq!(
                    request.uri().path(),
                    "/android.emulation.control.EmulatorController/getScreenshot"
                );
                assert_eq!(request.headers()["authorization"], "Bearer YQ==");
                let mut body = respond
                    .send_response(http::Response::new(()), false)
                    .unwrap();
                let image = Image {
                    image: vec![42; 1024 * 1024].into(),
                    ..Default::default()
                };
                body.send_data(frame(image).unwrap(), false).unwrap();
                let mut trailers = HeaderMap::new();
                trailers.insert("grpc-status", HeaderValue::from_static("0"));
                body.send_trailers(trailers).unwrap();
                conn.accept().await;
            };
            let client = async {
                let controller = Controller::connect(&record).await.unwrap();
                let image = controller
                    .get_screenshot(ImageFormat::default())
                    .await
                    .unwrap();
                assert_eq!(image.image.len(), 1024 * 1024);
            };
            futures_lite::future::zip(server, client).await;
        });
    }

    #[test]
    fn fragmented_screenshot_and_coalesced_next_frame() {
        let image = Image {
            image: vec![42; 17 * 1024 * 1024].into(),
            seq: 1,
            ..Default::default()
        };
        let wire = frame(image.clone()).unwrap();
        let mut buf = BytesMut::from(&wire[..3]);
        assert!(decode::<Image>(&mut buf).unwrap().is_none());
        buf.extend_from_slice(&wire[3..wire.len() - 1]);
        assert!(decode::<Image>(&mut buf).unwrap().is_none());
        buf.put_u8(*wire.last().unwrap());
        // Uncompressed Image with seq = 2 (field 5, varint).
        buf.extend_from_slice(&[0, 0, 0, 0, 2, 40, 2]);
        assert_eq!(decode::<Image>(&mut buf).unwrap().unwrap(), image);
        assert_eq!(decode::<Image>(&mut buf).unwrap().unwrap().seq, 2);
        assert!(buf.is_empty());
    }
}
