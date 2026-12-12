use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_acceptor::{Acceptor, BeginResult, DesktopSize};
use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_cliprdr::CliprdrServer;
use ironrdp_core::{decode, encode_vec, impl_as_any, Encode as _, WriteCursor};
use ironrdp_pdu::fast_path::{
    EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode,
};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::mcs::McsMessage;
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_pdu::rdp::capability_sets::{
    self, BitmapDrawingFlags, CapabilitySet, CmdFlags, GeneralExtraFlags, InputFlags,
    VirtualChannelFlags,
};
use ironrdp_pdu::rdp::client_info::Credentials;
use ironrdp_pdu::surface_commands::{ExtendedBitmapDataPdu, SurfaceBitsPdu, SurfaceCommand};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{Action, PduResult};
use ironrdp_rdpdr::pdu::efs::{
    ClientDriveLockControlResponse, ClientDriveNotifyChangeDirectoryResponse,
    ClientDriveQueryDirectoryResponse, ClientDriveQueryInformationResponse,
    ClientDriveQuerySecurityResponse, ClientDriveQueryVolumeInformationResponse,
    ClientDriveSetInformationResponse, ClientDriveSetSecurityResponse, DeviceAnnounceHeader,
    DeviceCloseResponse, DeviceControlResponse, DeviceCreateResponse, DeviceFlushBuffersResponse,
    DeviceReadResponse, DeviceWriteResponse,
};
use ironrdp_rdpdr::server::{RdpdrServer, RdpdrServerBackend};
use ironrdp_svc::{server_encode_svc_messages, SvcMessage};
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Notify;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::TlsAcceptor;
use uic::decisions::{Answer, DecisionRequest, DecisionResponse, InputBlock, Question, Usage};

const UIC_BIN: &str = env!("CARGO_BIN_EXE_uic");

// Distinct BGRX test color: B=210, G=120, R=30 -> RGB(30, 120, 210)
const TEST_R: u8 = 30;
const TEST_G: u8 = 120;
const TEST_B: u8 = 210;

const MOCK_CLIP_TEXT: &str = "hello from mock rdp server";
const MOCK_CLIP_FILE_NAME: &str = "hello.txt";
const MOCK_CLIP_FILE_BYTES: &[u8] = b"cliprdr file bytes\n";

#[derive(Debug)]
struct MockRdpdrServerBackend {
    announced: Arc<Mutex<Vec<(u32, String)>>>,
    removed: Arc<Mutex<Vec<u32>>>,
}

impl_as_any!(MockRdpdrServerBackend);

impl RdpdrServerBackend for MockRdpdrServerBackend {
    fn on_device_announce(&mut self, devices: &[DeviceAnnounceHeader]) -> Vec<(u32, bool)> {
        let mut out = Vec::with_capacity(devices.len());
        if let Ok(mut guard) = self.announced.lock() {
            for dev in devices {
                let name = String::from_utf8_lossy(dev.device_data())
                    .trim_end_matches('\0')
                    .to_string();
                guard.push((dev.device_id(), name));
                out.push((dev.device_id(), true));
            }
        }
        out
    }

    fn on_device_remove(&mut self, device_ids: &[u32]) {
        if let Ok(mut guard) = self.removed.lock() {
            guard.extend_from_slice(device_ids);
        }
    }

    fn on_client_name(&mut self, _computer_name: &str) {}
    fn on_create_complete(&mut self, _response: &DeviceCreateResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_close_complete(&mut self, _response: &DeviceCloseResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_read_complete(&mut self, _response: &DeviceReadResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_write_complete(&mut self, _response: &DeviceWriteResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_flush_buffers_complete(
        &mut self,
        _response: &DeviceFlushBuffersResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_device_control_complete(&mut self, _response: &DeviceControlResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_query_information_complete(
        &mut self,
        _response: &ClientDriveQueryInformationResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_set_information_complete(
        &mut self,
        _response: &ClientDriveSetInformationResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_query_directory_complete(
        &mut self,
        _response: &ClientDriveQueryDirectoryResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_notify_change_directory_complete(
        &mut self,
        _response: &ClientDriveNotifyChangeDirectoryResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_query_volume_information_complete(
        &mut self,
        _response: &ClientDriveQueryVolumeInformationResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_lock_control_complete(
        &mut self,
        _response: &ClientDriveLockControlResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_query_security_complete(
        &mut self,
        _response: &ClientDriveQuerySecurityResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_set_security_complete(
        &mut self,
        _response: &ClientDriveSetSecurityResponse,
    ) -> PduResult<()> {
        Ok(())
    }
}

enum MockServerClipEvent {
    Ready,
    FormatDataRequest(FormatDataRequest),
    FileContentsRequest(FileContentsRequest),
}

#[derive(Debug)]
struct MockCliprdrServerBackend {
    events: std::sync::mpsc::Sender<MockServerClipEvent>,
    client_copied_formats: Arc<Mutex<Vec<String>>>,
}

impl_as_any!(MockCliprdrServerBackend);

impl CliprdrBackend for MockCliprdrServerBackend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        let _ = self.events.send(MockServerClipEvent::Ready);
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        if let Ok(mut guard) = self.client_copied_formats.lock() {
            for f in available_formats {
                let label = f
                    .name
                    .as_ref()
                    .map(|n| n.value().to_string())
                    .unwrap_or_else(|| format!("id:{}", f.id.value()));
                guard.push(label);
            }
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let _ = self
            .events
            .send(MockServerClipEvent::FormatDataRequest(request));
    }

    fn on_format_data_response(&mut self, _response: FormatDataResponse<'_>) {}

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let _ = self
            .events
            .send(MockServerClipEvent::FileContentsRequest(request));
    }

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}

    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn elapsed_ms(&self, since: u64) -> u64 {
        self.now_ms().saturating_sub(since)
    }
}

struct MockRdpServer {
    port: u16,
    connections: Arc<AtomicUsize>,
    mouse_moves: Arc<AtomicUsize>,
    left_clicks: Arc<AtomicUsize>,
    right_clicks: Arc<AtomicUsize>,
    wheel_events: Arc<AtomicUsize>,
    scancode_events: Arc<AtomicUsize>,
    typed_unicode: Arc<Mutex<String>>,
    last_click_xy: Arc<Mutex<Option<(u16, u16)>>>,
    announced_drives: Arc<Mutex<Vec<(u32, String)>>>,
    removed_drives: Arc<Mutex<Vec<u32>>>,
    client_copied_formats: Arc<Mutex<Vec<String>>>,
    announce_files_notify: Arc<Notify>,
    drop_active_notify: Arc<Notify>,
    shutdown_notify: Arc<Notify>,
}

impl Drop for MockRdpServer {
    fn drop(&mut self) {
        self.drop_active_notify.notify_waiters();
        self.shutdown_notify.notify_waiters();
    }
}

impl MockRdpServer {
    async fn start(nla: bool, username: &str, password: &str, width: u16, height: u16) -> Self {
        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .expect("generate test TLS certificate");

        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.key_pair.serialize_der();

        let x509_cert = {
            use x509_cert::der::Decode as _;
            x509_cert::Certificate::from_der(&cert_der).expect("parse generated x509 cert")
        };
        let pub_key = ironrdp_tls::extract_tls_server_public_key(&x509_cert)
            .expect("extract server public key")
            .to_vec();

        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls_cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .expect("build rustls ServerConfig");
        let tls_acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();

        let connections = Arc::new(AtomicUsize::new(0));
        let mouse_moves = Arc::new(AtomicUsize::new(0));
        let left_clicks = Arc::new(AtomicUsize::new(0));
        let right_clicks = Arc::new(AtomicUsize::new(0));
        let wheel_events = Arc::new(AtomicUsize::new(0));
        let scancode_events = Arc::new(AtomicUsize::new(0));
        let typed_unicode = Arc::new(Mutex::new(String::new()));
        let last_click_xy = Arc::new(Mutex::new(None));
        let announced_drives = Arc::new(Mutex::new(Vec::new()));
        let removed_drives = Arc::new(Mutex::new(Vec::new()));
        let client_copied_formats = Arc::new(Mutex::new(Vec::new()));
        let announce_files_notify = Arc::new(Notify::new());
        let drop_active_notify = Arc::new(Notify::new());
        let shutdown_notify = Arc::new(Notify::new());

        let connections_c = Arc::clone(&connections);
        let mouse_moves_c = Arc::clone(&mouse_moves);
        let left_clicks_c = Arc::clone(&left_clicks);
        let right_clicks_c = Arc::clone(&right_clicks);
        let wheel_events_c = Arc::clone(&wheel_events);
        let scancode_events_c = Arc::clone(&scancode_events);
        let typed_unicode_c = Arc::clone(&typed_unicode);
        let last_click_xy_c = Arc::clone(&last_click_xy);
        let announced_drives_c = Arc::clone(&announced_drives);
        let removed_drives_c = Arc::clone(&removed_drives);
        let client_copied_formats_c = Arc::clone(&client_copied_formats);
        let announce_files_c = Arc::clone(&announce_files_notify);
        let drop_c = Arc::clone(&drop_active_notify);
        let shut_c = Arc::clone(&shutdown_notify);
        let user_owned = username.to_string();
        let pass_owned = password.to_string();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let listener = TcpListener::from_std(listener).unwrap();
                loop {
                    let accept = tokio::select! {
                        _ = shut_c.notified() => break,
                        res = listener.accept() => res,
                    };
                    let Ok((tcp, _)) = accept else {
                        break;
                    };
                    connections_c.fetch_add(1, Ordering::SeqCst);

                    let tls_acceptor = tls_acceptor.clone();
                    let pub_key = pub_key.clone();
                    let creds = if nla {
                        Some(Credentials {
                            username: user_owned.clone(),
                            password: pass_owned.clone(),
                            domain: None,
                        })
                    } else {
                        None
                    };
                    let mouse_moves = Arc::clone(&mouse_moves_c);
                    let left_clicks = Arc::clone(&left_clicks_c);
                    let right_clicks = Arc::clone(&right_clicks_c);
                    let wheel_events = Arc::clone(&wheel_events_c);
                    let scancode_events = Arc::clone(&scancode_events_c);
                    let typed_unicode = Arc::clone(&typed_unicode_c);
                    let last_click_xy = Arc::clone(&last_click_xy_c);
                    let announced_drives = Arc::clone(&announced_drives_c);
                    let removed_drives = Arc::clone(&removed_drives_c);
                    let client_copied_formats = Arc::clone(&client_copied_formats_c);
                    let announce_files = Arc::clone(&announce_files_c);
                    let drop_notify = Arc::clone(&drop_c);

                    tokio::task::spawn_local(async move {
                        let security = if nla {
                            SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX
                        } else {
                            SecurityProtocol::SSL
                        };
                        let size = DesktopSize { width, height };
                        let caps = server_capabilities(size);
                        let mut acceptor = Acceptor::new(security, size, caps, creds);

                        let (clip_ev_tx, clip_ev_rx) = std::sync::mpsc::channel();
                        acceptor.attach_static_channel(RdpdrServer::new(Box::new(
                            MockRdpdrServerBackend {
                                announced: announced_drives,
                                removed: removed_drives,
                            },
                        )));
                        acceptor.attach_static_channel(CliprdrServer::new(Box::new(
                            MockCliprdrServerBackend {
                                events: clip_ev_tx,
                                client_copied_formats,
                            },
                        )));

                        let framed = TokioFramed::new(tcp);
                        let Ok(BeginResult::ShouldUpgrade(raw_tcp)) =
                            ironrdp_acceptor::accept_begin(framed, &mut acceptor).await
                        else {
                            return;
                        };

                        let Ok(tls_stream) = tls_acceptor.accept(raw_tcp).await else {
                            return;
                        };
                        acceptor.mark_security_upgrade_as_done();

                        let mut tls_framed = TokioFramed::new(tls_stream);
                        let mut net_client = ReqwestNetworkClient::new();
                        if ironrdp_acceptor::accept_credssp(
                            &mut tls_framed,
                            &mut acceptor,
                            &mut net_client,
                            ironrdp_connector::ServerName::new("localhost"),
                            pub_key,
                            None,
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }

                        let Ok((mut tls_framed, mut acceptor_res)) =
                            ironrdp_acceptor::accept_finalize(tls_framed, &mut acceptor).await
                        else {
                            return;
                        };

                        let user_channel_id = acceptor_res.user_channel_id;
                        let rdpdr_ch_id = acceptor_res
                            .static_channels
                            .get_channel_id_by_type::<RdpdrServer>();
                        let cliprdr_ch_id = acceptor_res
                            .static_channels
                            .get_channel_id_by_type::<CliprdrServer>();

                        // Start negotiated RDPDR and CLIPRDR static virtual channels
                        for ch_id in [rdpdr_ch_id, cliprdr_ch_id].into_iter().flatten() {
                            if let Some(svc) =
                                acceptor_res.static_channels.get_by_channel_id_mut(ch_id)
                            {
                                if let Ok(msgs) = svc.start() {
                                    if !msgs.is_empty() {
                                        if let Ok(wire) = server_encode_svc_messages(
                                            msgs,
                                            ch_id,
                                            user_channel_id,
                                        ) {
                                            let _ = tls_framed.write_all(&wire).await;
                                        }
                                    }
                                }
                            }
                        }

                        // Send initial uncompressed 32bpp SurfaceBits frame painted with (TEST_R, TEST_G, TEST_B)
                        if send_solid_frame(&mut tls_framed, width, height, TEST_R, TEST_G, TEST_B)
                            .await
                            .is_err()
                        {
                            return;
                        }

                        // Active session read loop
                        loop {
                            // Drain any pending server-side CLIPRDR backend callbacks
                            if let Some(ch_id) = cliprdr_ch_id {
                                while let Ok(ev) = clip_ev_rx.try_recv() {
                                    let msgs: Vec<SvcMessage> = acceptor_res
                                        .static_channels
                                        .get_by_type_mut::<CliprdrServer>()
                                        .and_then(|s| s.channel_processor_downcast_mut::<CliprdrServer>())
                                        .map(|clip| handle_mock_clip_event(clip, ev))
                                        .unwrap_or_default();
                                    if !msgs.is_empty() {
                                        if let Ok(wire) = server_encode_svc_messages(
                                            msgs,
                                            ch_id,
                                            user_channel_id,
                                        ) {
                                            let _ = tls_framed.write_all(&wire).await;
                                        }
                                    }
                                }
                            }

                            let pdu = tokio::select! {
                                _ = drop_notify.notified() => break,
                                _ = announce_files.notified() => {
                                    if let Some(ch_id) = cliprdr_ch_id {
                                        let msgs: Vec<SvcMessage> = acceptor_res
                                            .static_channels
                                            .get_by_type_mut::<CliprdrServer>()
                                            .and_then(|s| s.channel_processor_downcast_mut::<CliprdrServer>())
                                            .and_then(|clip| {
                                                clip.initiate_file_copy(vec![
                                                    FileDescriptor::new(MOCK_CLIP_FILE_NAME)
                                                        .with_file_size(MOCK_CLIP_FILE_BYTES.len() as u64),
                                                ])
                                                .ok()
                                            })
                                            .map(Into::into)
                                            .unwrap_or_default();
                                        if !msgs.is_empty() {
                                            if let Ok(wire) = server_encode_svc_messages(
                                                msgs,
                                                ch_id,
                                                user_channel_id,
                                            ) {
                                                let _ = tls_framed.write_all(&wire).await;
                                            }
                                        }
                                    }
                                    continue;
                                }
                                res = tls_framed.read_pdu() => res,
                            };
                            let Ok((action, payload)) = pdu else {
                                break;
                            };
                            match action {
                                Action::FastPath => {
                                    if let Ok(fp) = decode::<FastPathInput>(&payload) {
                                        for ev in fp.input_events() {
                                            match *ev {
                                                FastPathInputEvent::MouseEvent(m) => {
                                                    if m.flags.contains(PointerFlags::MOVE) {
                                                        mouse_moves.fetch_add(1, Ordering::SeqCst);
                                                    }
                                                    if m.flags.contains(PointerFlags::DOWN) {
                                                        if m.flags
                                                            .contains(PointerFlags::LEFT_BUTTON)
                                                        {
                                                            left_clicks
                                                                .fetch_add(1, Ordering::SeqCst);
                                                            *last_click_xy.lock().unwrap() =
                                                                Some((m.x_position, m.y_position));
                                                        }
                                                        if m.flags
                                                            .contains(PointerFlags::RIGHT_BUTTON)
                                                        {
                                                            right_clicks
                                                                .fetch_add(1, Ordering::SeqCst);
                                                        }
                                                    }
                                                    if m.flags
                                                        .contains(PointerFlags::VERTICAL_WHEEL)
                                                        || m.flags.contains(
                                                            PointerFlags::HORIZONTAL_WHEEL,
                                                        )
                                                    {
                                                        wheel_events.fetch_add(1, Ordering::SeqCst);
                                                    }
                                                }
                                                FastPathInputEvent::KeyboardEvent(_flags, _code) => {
                                                    scancode_events.fetch_add(1, Ordering::SeqCst);
                                                }
                                                FastPathInputEvent::UnicodeKeyboardEvent(
                                                    flags,
                                                    code,
                                                ) if !flags.contains(KeyboardFlags::RELEASE) => {
                                                    if let Some(ch) =
                                                        char::from_u32(u32::from(code))
                                                    {
                                                        typed_unicode.lock().unwrap().push(ch);
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                                Action::X224 => {
                                    let mut handled_svc = false;
                                    if let Ok(X224(McsMessage::SendDataRequest(sdr))) =
                                        decode::<X224<McsMessage<'_>>>(&payload)
                                    {
                                        if let Some(svc) = acceptor_res
                                            .static_channels
                                            .get_by_channel_id_mut(sdr.channel_id)
                                        {
                                            handled_svc = true;
                                            if let Ok(msgs) = svc.process(&sdr.user_data) {
                                                if !msgs.is_empty() {
                                                    if let Ok(wire) = server_encode_svc_messages(
                                                        msgs,
                                                        sdr.channel_id,
                                                        user_channel_id,
                                                    ) {
                                                        let _ = tls_framed.write_all(&wire).await;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !handled_svc {
                                        // On any X224 IO-channel PDU (e.g. RefreshRect / SuppressOutput), re-send frame
                                        let _ = send_solid_frame(
                                            &mut tls_framed,
                                            width,
                                            height,
                                            TEST_R,
                                            TEST_G,
                                            TEST_B,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                    });
                }
            });
        });

        Self {
            port,
            connections,
            mouse_moves,
            left_clicks,
            right_clicks,
            wheel_events,
            scancode_events,
            typed_unicode,
            last_click_xy,
            announced_drives,
            removed_drives,
            client_copied_formats,
            announce_files_notify,
            drop_active_notify,
            shutdown_notify,
        }
    }
}

fn handle_mock_clip_event(clip: &mut CliprdrServer, ev: MockServerClipEvent) -> Vec<SvcMessage> {
    match ev {
        MockServerClipEvent::Ready => {
            let formats = [ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)];
            clip.initiate_copy(&formats).map(Into::into).unwrap_or_default()
        }
        MockServerClipEvent::FormatDataRequest(req) => {
            let resp = if req.format == ClipboardFormatId::CF_UNICODETEXT {
                let mut bytes = Vec::with_capacity((MOCK_CLIP_TEXT.len() + 1) * 2);
                for u in MOCK_CLIP_TEXT.encode_utf16() {
                    bytes.extend_from_slice(&u.to_le_bytes());
                }
                bytes.extend_from_slice(&0u16.to_le_bytes());
                FormatDataResponse::new_data(bytes)
            } else {
                FormatDataResponse::new_error()
            };
            clip.submit_format_data(resp)
                .map(Into::into)
                .unwrap_or_default()
        }
        MockServerClipEvent::FileContentsRequest(req) => {
            let resp = if req.flags.contains(FileContentsFlags::SIZE) {
                FileContentsResponse::new_size_response(
                    req.stream_id,
                    MOCK_CLIP_FILE_BYTES.len() as u64,
                )
            } else if req.flags.contains(FileContentsFlags::RANGE) {
                let start = usize::try_from(req.position).unwrap_or(MOCK_CLIP_FILE_BYTES.len());
                let end = start
                    .saturating_add(req.requested_size as usize)
                    .min(MOCK_CLIP_FILE_BYTES.len());
                let slice = MOCK_CLIP_FILE_BYTES
                    .get(start..end)
                    .unwrap_or(&[])
                    .to_vec();
                FileContentsResponse::new_data_response(req.stream_id, slice)
            } else {
                FileContentsResponse::new_error(req.stream_id)
            };
            clip.submit_file_contents(resp)
                .map(Into::into)
                .unwrap_or_default()
        }
    }
}

fn server_capabilities(size: DesktopSize) -> Vec<CapabilitySet> {
    vec![
        CapabilitySet::General(capability_sets::General {
            extra_flags: GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED,
            refresh_rect_support: true,
            suppress_output_support: true,
            ..Default::default()
        }),
        CapabilitySet::Bitmap(capability_sets::Bitmap {
            pref_bits_per_pix: 32,
            desktop_width: size.width,
            desktop_height: size.height,
            desktop_resize_flag: true,
            drawing_flags: BitmapDrawingFlags::empty(),
        }),
        CapabilitySet::Order(capability_sets::Order::new(
            capability_sets::OrderFlags::empty(),
            capability_sets::OrderSupportExFlags::empty(),
            2048,
            224,
        )),
        CapabilitySet::SurfaceCommands(capability_sets::SurfaceCommands {
            flags: CmdFlags::all(),
        }),
        CapabilitySet::Pointer(capability_sets::Pointer {
            color_pointer_cache_size: 20,
            pointer_cache_size: 20,
        }),
        CapabilitySet::Input(capability_sets::Input {
            input_flags: InputFlags::SCANCODES
                | InputFlags::MOUSEX
                | InputFlags::FASTPATH_INPUT
                | InputFlags::UNICODE
                | InputFlags::FASTPATH_INPUT_2,
            keyboard_layout: 0x0409,
            keyboard_type: None,
            keyboard_subtype: 0,
            keyboard_function_key: 12,
            keyboard_ime_filename: String::new(),
        }),
        CapabilitySet::VirtualChannel(capability_sets::VirtualChannel {
            flags: VirtualChannelFlags::NO_COMPRESSION,
            chunk_size: None,
        }),
        CapabilitySet::MultiFragmentUpdate(capability_sets::MultifragmentUpdate {
            max_request_size: 65535 * 4,
        }),
    ]
}

async fn send_solid_frame<S>(
    framed: &mut TokioFramed<S>,
    width: u16,
    height: u16,
    r: u8,
    g: u8,
    b: u8,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + Sync,
{
    // Send in horizontal strips so each FastPath fragment stays comfortably below 16 KiB
    const STRIP_H: u16 = 8;
    let mut y = 0u16;
    while y < height {
        let h = STRIP_H.min(height - y);
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(h) * 4);
        for _ in 0..(usize::from(width) * usize::from(h)) {
            pixels.extend_from_slice(&[b, g, r, 0xFF]); // BgrX32
        }
        let cmd = SurfaceCommand::SetSurfaceBits(SurfaceBitsPdu {
            destination: ExclusiveRectangle {
                left: 0,
                top: y,
                right: width,
                bottom: y + h,
            },
            extended_bitmap_data: ExtendedBitmapDataPdu {
                bpp: 32,
                codec_id: 0,
                width,
                height: h,
                header: None,
                data: &pixels,
            },
        });
        let payload = encode_vec(&cmd).expect("encode SurfaceCommand");
        let update = FastPathUpdatePdu {
            fragmentation: Fragmentation::Single,
            update_code: UpdateCode::SurfaceCommands,
            compression_flags: None,
            compression_type: None,
            data: &payload,
        };
        let header = FastPathHeader::new(EncryptionFlags::empty(), update.size());
        let mut wire = vec![0u8; header.size() + update.size()];
        let mut cursor = WriteCursor::new(&mut wire);
        header.encode(&mut cursor).unwrap();
        update.encode(&mut cursor).unwrap();
        let written = cursor.pos();
        framed.write_all(&wire[..written]).await?;
        y += h;
    }
    Ok(())
}

/// Deterministic mock Gemini Decisions API server tailored for RDP 2-stage grid click, assert, and choose.
struct MockRdpDecisionsServer {
    endpoint: String,
    calls: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockRdpDecisionsServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = format!("http://127.0.0.1:{port}/v1beta/decisions");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&calls_c);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(8192);
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    let body = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(h_end) = header_end {
                            if buf.len() >= h_end + content_len {
                                break buf[h_end..h_end + content_len].to_vec();
                            }
                        }
                    };

                    calls.fetch_add(1, Ordering::SeqCst);
                    let req: DecisionRequest = serde_json::from_slice(&body).unwrap();
                    assert!(
                        req.input.iter().any(|b| matches!(b, InputBlock::Image { data, .. } if !data.is_empty())),
                        "RDP Decisions call must include non-empty JPEG"
                    );

                    let mut answers = BTreeMap::new();
                    for (k, q) in &req.questions {
                        match q {
                            Question::Choice { criteria, .. } => {
                                let chosen = if criteria.contains_key("c6") {
                                    "c6".to_string()
                                } else if criteria.contains_key("s10") {
                                    "s10".to_string()
                                } else if criteria.contains_key("desktop") {
                                    "desktop".to_string()
                                } else {
                                    criteria.keys().next().cloned().unwrap_or_default()
                                };
                                let mut probs = BTreeMap::new();
                                for ck in criteria.keys() {
                                    probs.insert(ck.clone(), if ck == &chosen { 0.95 } else { 0.01 });
                                }
                                answers.insert(
                                    k.clone(),
                                    Answer::Choice {
                                        choice: chosen,
                                        probabilities: probs,
                                        confidence: 0.95,
                                        applicability: Some(1.0),
                                    },
                                );
                            }
                            Question::Noul { instructions } => {
                                let is_true = !instructions.to_lowercase().contains("unicorn");
                                let p = if is_true { 0.96 } else { 0.04 };
                                answers.insert(
                                    k.clone(),
                                    Answer::Noul {
                                        value: is_true,
                                        noul: p,
                                        true_probability: Some(p),
                                        false_probability: Some(1.0 - p),
                                        confidence: 0.96,
                                        applicability: Some(1.0),
                                    },
                                );
                            }
                        }
                    }

                    let resp_obj = DecisionResponse {
                        answers,
                        usage: Some(Usage {
                            total_tokens: 256,
                            total_input_tokens: 256,
                            total_output_tokens: 0,
                        }),
                    };
                    let json = serde_json::to_string(&resp_obj).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        Self {
            endpoint,
            calls,
            _handle: handle,
        }
    }
}

async fn run_uic_with_stdin(
    session_dir: &Path,
    decisions_endpoint: &str,
    stdin_data: Option<&str>,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> (i32, String, String) {
    let mut cmd = Command::new(UIC_BIN);
    cmd.args(args)
        .env("UIC_SESSION_DIR", session_dir)
        .env("UIC_DECISIONS_URL", decisions_endpoint)
        .env("GEMINI_API_KEY", "test-key")
        .env_remove("UIC_CDP_URL")
        .env_remove("UIC_SESSION")
        .env_remove("UIC_VNC_URL")
        .env_remove("UIC_RDP_URL")
        .env_remove("UIC_RDP_USERNAME")
        .env_remove("UIC_RDP_PASSWORD")
        .env_remove("UIC_RDP_DOMAIN")
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn uic");
    if let Some(input) = stdin_data {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).await.unwrap();
        drop(stdin);
    }

    let out = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("uic CLI command timed out")
        .expect("wait_with_output failed");

    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[tokio::test]
async fn test_persistent_rdp_session_nla_single_connection_and_secret_safety() {
    let server = MockRdpServer::start(true, "alice", "Sup3rS3cret!", 320, 240).await;
    let mock = MockRdpDecisionsServer::start().await;
    let session_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();
    let rdp_url = format!("rdp://127.0.0.1:{}", server.port);

    // 0. Wrong password must fail NLA authentication cleanly
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        Some("wrong-password\n"),
        &[],
        &[
            "session",
            "start",
            "--rdp",
            "--rdp-url",
            &rdp_url,
            "-u",
            "alice",
            "--password-stdin",
            "--security",
            "nla",
        ],
    )
    .await;
    assert_ne!(code, 0, "wrong password must fail NLA auth");
    assert!(
        stderr.to_lowercase().contains("rdp") || stderr.to_lowercase().contains("auth"),
        "expected RDP error in stderr: {stderr}"
    );
    let connections_after_failed = server.connections.load(Ordering::SeqCst);
    assert_eq!(connections_after_failed, 1);

    // 1. Start persistent RDP session using --password-stdin with default `--security auto`
    //    (negotiates NLA automatically when the server supports it; defaults to session name "rdp")
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        Some("Sup3rS3cret!\n"),
        &[],
        &[
            "session",
            "start",
            "--rdp",
            "--rdp-url",
            &rdp_url,
            "-u",
            "alice",
            "--password-stdin",
            "--width",
            "320",
            "--height",
            "240",
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp session start failed: stdout={stdout} stderr={stderr}");
    let start_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(start_json["name"], "rdp");
    assert_eq!(start_json["kind"], "rdp");
    assert_eq!(start_json["endpoint"], rdp_url);
    assert_eq!(start_json["rdp_width"], 320);
    assert_eq!(start_json["rdp_height"], 240);
    assert_eq!(start_json["rdp_username"], "alice");

    // Verify human-readable `uic session status` displays RDP dimensions & username without password
    let (code, status_human, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["session", "status", "--name", "rdp"],
    )
    .await;
    assert_eq!(code, 0, "rdp session status failed: {stderr}");
    assert!(status_human.contains("kind=rdp"), "status={status_human}");
    assert!(status_human.contains("rdp=320x240 user=alice"), "status={status_human}");
    assert!(!status_human.contains("Sup3rS3cret!"));

    // Verify password is NEVER leaked into metadata JSON, log file, or status output
    let meta_contents = std::fs::read_to_string(session_dir.path().join("rdp.json")).unwrap();
    let log_contents = std::fs::read_to_string(session_dir.path().join("rdp.log")).unwrap_or_default();
    assert!(!meta_contents.contains("Sup3rS3cret!"));
    assert!(!log_contents.contains("Sup3rS3cret!"));
    assert!(!stdout.contains("Sup3rS3cret!"));

    // 2. PNG screenshot: verify exact dimensions AND exact RGB pixels decoded from RDP SurfaceBits
    let png_path = out_dir.path().join("desktop.png");
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["rdp", "screenshot", "-o", png_path.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "rdp png screenshot failed: {stderr}");
    let png_bytes = std::fs::read(&png_path).unwrap();
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    let decoded = image::load_from_memory(&png_bytes).unwrap().to_rgb8();
    assert_eq!(decoded.dimensions(), (320, 240));
    let px = decoded.get_pixel(160, 120);
    assert_eq!(px.0, [TEST_R, TEST_G, TEST_B]);

    // 3. JPEG screenshot with --refresh
    let jpg_path = out_dir.path().join("desktop.jpg");
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &[
            "rdp",
            "screenshot",
            "-o",
            jpg_path.to_str().unwrap(),
            "--refresh",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp jpg screenshot failed: {stderr}");
    assert!(std::fs::read(&jpg_path).unwrap().starts_with(&[0xFF, 0xD8]));

    // 4. Mouse click-xy (left, right, double), move, drag, scroll
    for args in [
        vec!["rdp", "click-xy", "40", "50"],
        vec!["rdp", "click-xy", "60", "70", "--right"],
        vec!["rdp", "click-xy", "80", "90", "--double"],
        vec!["rdp", "move", "100", "110"],
        vec!["rdp", "drag", "10", "10", "90", "80"],
        vec!["rdp", "scroll", "2", "--x", "50", "--y", "50"],
        vec!["rdp", "scroll", "-1", "--horizontal"],
    ] {
        let (code, _, stderr) =
            run_uic_with_stdin(session_dir.path(), &mock.endpoint, None, &[], &args).await;
        assert_eq!(code, 0, "command {:?} failed: {stderr}", args);
    }

    // 5. Type (normal + --clear + --submit, and --text-stdin) + key chord
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["rdp", "type", "Hello RDP!", "--clear", "--submit"],
    )
    .await;
    assert_eq!(code, 0, "rdp type failed: {stderr}");

    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        Some("secret-via-stdin\n"),
        &[],
        &["rdp", "type", "--text-stdin"],
    )
    .await;
    assert_eq!(code, 0, "rdp type --text-stdin failed: {stderr}");

    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["rdp", "key", "Ctrl+Shift+Esc"],
    )
    .await;
    assert_eq!(code, 0, "rdp key chord failed: {stderr}");

    // 6. Visual 2-stage Decisions API click, assert (pass & fail), and choose
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["rdp", "click", "Save button", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp visual click failed: {stderr}");
    let click_out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(click_out["coarse_cell"], "c6");
    assert_eq!(click_out["fine_cell"], "s10");
    assert!(click_out["x"].as_u64().unwrap() < 320);
    assert!(click_out["y"].as_u64().unwrap() < 240);

    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["rdp", "assert", "Desktop is visible", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp assert pass failed: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["passed"], true);

    let (code, stdout, _) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["rdp", "assert", "Unicorn banner is visible", "--json"],
    )
    .await;
    assert_ne!(code, 0, "rdp assert fail must exit non-zero");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["passed"], false);

    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &[
            "rdp",
            "choose",
            "Screen state?",
            "-o",
            "desktop=Logged in desktop",
            "-o",
            "locked=Lock screen",
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp choose failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["choice"],
        "desktop"
    );

    // 7. Stop session cleanly
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        &mock.endpoint,
        None,
        &[],
        &["session", "stop", "--name", "rdp", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp session stop failed: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["stopped"], true);

    // CRITICAL: Across ALL 14+ CLI invocations, the server received ONLY 1 connection for the session!
    assert_eq!(
        server.connections.load(Ordering::SeqCst) - connections_after_failed,
        1,
        "expected exactly 1 RDP connection across the entire persistent session"
    );
    assert!(server.mouse_moves.load(Ordering::SeqCst) >= 10);
    assert!(server.left_clicks.load(Ordering::SeqCst) >= 5);
    assert!(server.right_clicks.load(Ordering::SeqCst) >= 1);
    assert!(server.wheel_events.load(Ordering::SeqCst) >= 3);
    assert!(server.scancode_events.load(Ordering::SeqCst) >= 10);
    assert_eq!(
        server.typed_unicode.lock().unwrap().as_str(),
        "Hello RDP!secret-via-stdin"
    );
    assert!(mock.calls.load(Ordering::SeqCst) >= 5);
}

#[tokio::test]
async fn test_rdp_tls_oneshot_jsonl_shell_and_disconnect_cleanup() {
    let server = MockRdpServer::start(false, "", "", 256, 192).await;
    let session_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();
    let rdp_url = format!("rdp://127.0.0.1:{}", server.port);

    // 1. One-shot `uic rdp` screenshot with default `--security auto` falling back to TLS-only server
    let shot = out_dir.path().join("oneshot.png");
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &[
            "rdp",
            "--rdp-url",
            &rdp_url,
            "--width",
            "256",
            "--height",
            "192",
            "screenshot",
            "-o",
            shot.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(code, 0, "one-shot rdp tls screenshot failed: {stderr}");
    let img = image::open(&shot).unwrap().to_rgb8();
    assert_eq!(img.dimensions(), (256, 192));
    assert_eq!(img.get_pixel(10, 10).0, [TEST_R, TEST_G, TEST_B]);

    // 2. Direct JSONL shell over a single RDP connection
    let shell_shot = out_dir.path().join("shell.jpg");
    let jsonl = format!(
        "{{\"op\":\"rdp_screenshot\",\"out\":\"{}\"}}\n\
         {{\"op\":\"rdp_click_xy\",\"x\":25,\"y\":35}}\n\
         {{\"op\":\"rdp_type\",\"text\":\"shell-ok\",\"submit\":true}}\n\
         {{\"op\":\"rdp_key\",\"chord\":\"Alt+F4\"}}\n",
        shell_shot.display()
    );
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        Some(&jsonl),
        &[],
        &[
            "shell",
            "--jsonl",
            "--direct",
            "--rdp",
            "--rdp-url",
            &rdp_url,
            "--security",
            "tls",
            "--width",
            "256",
            "--height",
            "192",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp shell --jsonl failed: stdout={stdout} stderr={stderr}");
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert!(lines.iter().all(|l| l["ok"] == true), "lines={lines:?}");
    assert!(std::fs::read(&shell_shot).unwrap().starts_with(&[0xFF, 0xD8]));
    assert_eq!(*server.last_click_xy.lock().unwrap(), Some((25, 35)));
    assert_eq!(server.typed_unicode.lock().unwrap().as_str(), "shell-ok");

    // 3. Persistent RDP session must auto-exit & clean up socket when remote RDP server disconnects
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &[
            "session",
            "start",
            "--name",
            "ephemeral-rdp",
            "--rdp",
            "--rdp-url",
            &rdp_url,
            "--security",
            "tls",
        ],
    )
    .await;
    assert_eq!(code, 0, "ephemeral rdp start failed: {stderr}");
    let sock = session_dir.path().join("ephemeral-rdp.sock");
    assert!(sock.exists());

    // Drop the server-side connection underneath the daemon
    server.drop_active_notify.notify_waiters();

    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        !sock.exists(),
        "RDP session daemon should auto-exit and unlink socket after server disconnect"
    );
}

#[tokio::test]
async fn test_rdp_file_transfer_rdpdr_shares_and_cliprdr() {
    let server = MockRdpServer::start(false, "", "", 320, 240).await;
    let session_dir = TempDir::new().unwrap();
    let share_dir1 = TempDir::new().unwrap();
    let share_dir2 = TempDir::new().unwrap();
    let dl_dir = TempDir::new().unwrap();
    let stage_file = share_dir2.path().join("staged.txt");
    std::fs::write(&stage_file, b"staged payload").unwrap();

    let rdp_url = format!("rdp://127.0.0.1:{}", server.port);
    let share_arg = format!("testshare={}", share_dir1.path().display());

    // 1. Start persistent RDP session with initial --share-dir
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &[
            "session",
            "start",
            "--name",
            "xfer",
            "--rdp",
            "--rdp-url",
            &rdp_url,
            "--security",
            "tls",
            "--share-dir",
            &share_arg,
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp start with --share-dir failed: stdout={stdout} stderr={stderr}");

    // Wait briefly for RDPDR UserLoggedon -> ClientDeviceListAnnounce -> ServerDeviceAnnounceResponse
    // and CLIPRDR MonitorReady -> FormatList handshake to settle
    let mut initial_active = false;
    for _ in 0..30 {
        let (code, out, _) = run_uic_with_stdin(
            session_dir.path(),
            "http://127.0.0.1:1",
            None,
            &[],
            &["--session", "xfer", "rdp", "share", "list", "--json"],
        )
        .await;
        if code == 0 {
            let v: Value = serde_json::from_str(&out).unwrap();
            let shares = v.as_array().unwrap();
            if shares.len() == 1
                && shares[0]["name"] == "testshare"
                && shares[0]["status"]["state"] == "active"
            {
                assert_eq!(shares[0]["unc_path"], r"\\tsclient\testshare");
                initial_active = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(initial_active, "initial --share-dir did not become active over RDPDR");

    // Verify `uic session status` reports the mounted share
    let (code, status_human, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &["session", "status", "--name", "xfer"],
    )
    .await;
    assert_eq!(code, 0, "session status failed: {stderr}");
    assert!(
        status_human.contains(r"\\tsclient\testshare"),
        "expected share UNC in status: {status_human}"
    );

    // 2. Dynamically hot-plug a second share via `uic rdp share add`
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &[
            "--session",
            "xfer",
            "rdp",
            "share",
            "add",
            share_dir2.path().to_str().unwrap(),
            "--name",
            "dynshare",
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp share add failed: stdout={stdout} stderr={stderr}");
    let added: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(added["name"], "dynshare");
    assert_eq!(added["unc_path"], r"\\tsclient\dynshare");
    assert_eq!(added["status"]["state"], "active");

    // 3. Dynamically unmount `dynshare` via `uic rdp share remove`
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &["--session", "xfer", "rdp", "share", "remove", "dynshare", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp share remove failed: stdout={stdout} stderr={stderr}");
    let removed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["share"]["name"], "dynshare");

    let (code, stdout, _) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &["--session", "xfer", "rdp", "share", "list", "--json"],
    )
    .await;
    assert_eq!(code, 0);
    let remaining: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(remaining.as_array().unwrap().len(), 1);

    // 4. Read remote clipboard text over CLIPRDR (`uic rdp clipboard get`) + JSONL `rdp_clipboard_get`
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &["--session", "xfer", "rdp", "clipboard", "get", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp clipboard get failed: stdout={stdout} stderr={stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["text"],
        MOCK_CLIP_TEXT
    );

    let jsonl_text = "{\"op\":\"rdp_share_list\"}\n{\"op\":\"rdp_clipboard_get\"}\n";
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        Some(jsonl_text),
        &[],
        &["--session", "xfer", "shell", "--jsonl"],
    )
    .await;
    assert_eq!(code, 0, "rdp jsonl text ops failed: stdout={stdout} stderr={stderr}");
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| l["ok"] == true), "lines={lines:?}");
    assert_eq!(lines[0]["data"][0]["name"], "testshare");
    assert_eq!(lines[1]["data"]["text"], MOCK_CLIP_TEXT);

    // 5. Simulate user copying a file on the remote Windows desktop -> server calls initiate_file_copy
    server.announce_files_notify.notify_waiters();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &["--session", "xfer", "rdp", "clipboard", "files", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp clipboard files failed: stdout={stdout} stderr={stderr}");
    let files_val: Value = serde_json::from_str(&stdout).unwrap();
    let files_arr = files_val.as_array().unwrap();
    assert_eq!(files_arr.len(), 1);
    assert_eq!(files_arr[0]["name"], MOCK_CLIP_FILE_NAME);
    assert_eq!(files_arr[0]["size"], MOCK_CLIP_FILE_BYTES.len() as u64);

    // 6. Download remote clipboard files via CLIPRDR FileContentsRequest
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &[
            "--session",
            "xfer",
            "rdp",
            "clipboard",
            "download",
            "-o",
            dl_dir.path().to_str().unwrap(),
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp clipboard download failed: stdout={stdout} stderr={stderr}");
    let dl_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(dl_val["total_bytes"], MOCK_CLIP_FILE_BYTES.len() as u64);
    let downloaded_bytes = std::fs::read(dl_dir.path().join(MOCK_CLIP_FILE_NAME)).unwrap();
    assert_eq!(downloaded_bytes, MOCK_CLIP_FILE_BYTES);

    // 7. JSONL shell op for `rdp_clipboard_files`
    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        Some("{\"op\":\"rdp_clipboard_files\"}\n"),
        &[],
        &["--session", "xfer", "shell", "--jsonl"],
    )
    .await;
    assert_eq!(code, 0, "rdp jsonl files op failed: stdout={stdout} stderr={stderr}");
    let file_line: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(file_line["ok"], true);
    assert_eq!(file_line["data"][0]["name"], MOCK_CLIP_FILE_NAME);

    // 8. Push text & stage local file onto remote clipboard over CLIPRDR
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        Some("copied-via-stdin\n"),
        &[],
        &["--session", "xfer", "rdp", "clipboard", "set", "--text-stdin", "--json"],
    )
    .await;
    assert_eq!(code, 0, "rdp clipboard set failed: {stderr}");

    let (code, stdout, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &[
            "--session",
            "xfer",
            "rdp",
            "clipboard",
            "stage",
            stage_file.to_str().unwrap(),
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "rdp clipboard stage failed: stdout={stdout} stderr={stderr}");
    let staged_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(staged_val["files"][0]["name"], "staged.txt");
    assert_eq!(staged_val["files"][0]["size"], 14);

    // Wait briefly so mock server finishes processing the final FormatList PDU
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 9. Stop session cleanly and verify server saw both announced drives, the removal, and client clipboard copies
    let (code, _, stderr) = run_uic_with_stdin(
        session_dir.path(),
        "http://127.0.0.1:1",
        None,
        &[],
        &["session", "stop", "--name", "xfer", "--json"],
    )
    .await;
    assert_eq!(code, 0, "session stop failed: {stderr}");

    let announced = server.announced_drives.lock().unwrap().clone();
    assert!(
        announced.iter().any(|(_, n)| n == "testshare"),
        "server did not record testshare announce: {announced:?}"
    );
    assert!(
        announced.iter().any(|(_, n)| n == "dynshare"),
        "server did not record dynshare announce: {announced:?}"
    );
    assert!(
        !server.removed_drives.lock().unwrap().is_empty(),
        "server did not record dynshare removal"
    );
    let copied = server.client_copied_formats.lock().unwrap().clone();
    assert!(
        copied.iter().any(|f| f == "FileGroupDescriptorW"),
        "server did not observe client FileGroupDescriptorW staging: {copied:?}"
    );
}
