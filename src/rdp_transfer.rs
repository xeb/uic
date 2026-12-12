//! Pure-Rust RDP file transfer & clipboard backends (`MS-RDPEFS` / RDPDR and `MS-RDPECLIP` / CLIPRDR).
//!
//! - [`MultiDriveRdpdrBackend`]: routes RDPDR filesystem IRPs by `device_id` to per-share sandboxed
//!   `NixRdpdrBackend` instances, enabling multiple initial `--share-dir` mounts and runtime dynamic
//!   hotplug/unplug (`share add` / `share remove` / `share list`).
//! - [`UicCliprdrBackend`]: headless CLIPRDR backend for remote/local text clipboard sync and
//!   stream-based clipboard file download & upload (`FileGroupDescriptorW` + `FileContents`).

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, DeviceIoRequest, NtStatus,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::RdpdrBackend;
use ironrdp_svc::SvcMessage;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};

use crate::error::{Result, UicError};

/// First device ID assigned to redirected filesystem shares.
pub const FIRST_SHARE_DEVICE_ID: u32 = 1;

/// Maximum single file size accepted during clipboard chunked fetch (512 MiB).
pub const MAX_CLIPBOARD_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Chunk size used when requesting file bytes over CLIPRDR (256 KiB).
pub const CLIPBOARD_FETCH_CHUNK_SIZE: u32 = 256 * 1024;

/// Specification of a local directory to share with the remote RDP desktop (`\\tsclient\<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdpShareSpec {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RdpShareStatus {
    Pending,
    Active,
    Rejected { status_code: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpShareInfo {
    pub device_id: u32,
    pub name: String,
    pub unc_path: String,
    pub local_path: String,
    pub status: RdpShareStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpClipboardFile {
    pub index: usize,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpTransferredFile {
    pub path: String,
    pub bytes: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpClipboardDownloadOutcome {
    pub out_dir: String,
    pub files: Vec<RdpTransferredFile>,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpTransferOutcome {
    pub method: String,
    pub source: String,
    pub destination: String,
    pub files: Vec<RdpTransferredFile>,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
}

/// Parses `[NAME=]PATH` into a validated [`RdpShareSpec`].
///
/// If `NAME=` is omitted, derives the share name from the directory basename.
pub fn parse_share_spec(raw: &str) -> Result<RdpShareSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UicError::Config("RDP share specification cannot be empty".into()));
    }

    let (explicit_name, path_str) = if let Some((lhs, rhs)) = trimmed.split_once('=') {
        if !lhs.is_empty() && !lhs.contains('/') && !lhs.contains('\\') && !rhs.is_empty() {
            (Some(lhs.trim()), rhs.trim())
        } else {
            (None, trimmed)
        }
    } else {
        (None, trimmed)
    };

    let raw_path = PathBuf::from(path_str);
    let canonical = std::fs::canonicalize(&raw_path).map_err(|e| {
        UicError::Config(format!(
            "RDP share directory '{}' does not exist or cannot be accessed: {e}",
            raw_path.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(UicError::Config(format!(
            "RDP share path '{}' is not a directory",
            canonical.display()
        )));
    }

    let name = match explicit_name {
        Some(n) => sanitize_share_name(n)?,
        None => {
            let base = canonical
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("share");
            sanitize_share_name(base)?
        }
    };

    Ok(RdpShareSpec {
        name,
        path: canonical,
    })
}

pub fn sanitize_share_name(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        return Err(UicError::Config(format!(
            "invalid RDP share name '{raw}': must contain letters or digits"
        )));
    }
    Ok(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// RDPDR Multi-Drive Backend (MS-RDPEFS)
// ---------------------------------------------------------------------------

struct DriveEntry {
    name: String,
    local_path: PathBuf,
    status: RdpShareStatus,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    backend: ironrdp_rdpdr_native::backend::NixRdpdrBackend,
}

impl std::fmt::Debug for DriveEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriveEntry")
            .field("name", &self.name)
            .field("local_path", &self.local_path)
            .field("status", &self.status)
            .finish()
    }
}

#[derive(Debug)]
pub struct RdpdrShareRegistry {
    next_device_id: u32,
    drives: HashMap<u32, DriveEntry>,
    /// Set once the server has completed RDPDR initialization or announced any device.
    channel_seen: bool,
    notify: Arc<Notify>,
}

pub type ShareRegistryInit = (Arc<Mutex<RdpdrShareRegistry>>, Vec<(u32, String)>, Arc<Notify>);

impl RdpdrShareRegistry {
    pub fn new(initial: &[RdpShareSpec]) -> ShareRegistryInit {
        let notify = Arc::new(Notify::new());
        let mut reg = Self {
            next_device_id: FIRST_SHARE_DEVICE_ID,
            drives: HashMap::new(),
            channel_seen: false,
            notify: Arc::clone(&notify),
        };
        let mut initial_pairs = Vec::with_capacity(initial.len());
        for spec in initial {
            let id = reg.insert_entry(spec.name.clone(), spec.path.clone());
            initial_pairs.push((id, spec.name.clone()));
        }
        (Arc::new(Mutex::new(reg)), initial_pairs, notify)
    }

    fn insert_entry(&mut self, name: String, local_path: PathBuf) -> u32 {
        let id = self.next_device_id;
        self.next_device_id = self.next_device_id.saturating_add(1);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let backend = ironrdp_rdpdr_native::backend::NixRdpdrBackend::new(
            local_path.to_string_lossy().into_owned(),
        );
        self.drives.insert(
            id,
            DriveEntry {
                name,
                local_path,
                status: RdpShareStatus::Pending,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                backend,
            },
        );
        id
    }

    pub fn register_dynamic(&mut self, spec: RdpShareSpec) -> Result<(u32, RdpShareInfo)> {
        if self
            .drives
            .values()
            .any(|d| d.name.eq_ignore_ascii_case(&spec.name))
        {
            return Err(UicError::Config(format!(
                "RDP share named '{}' is already mounted",
                spec.name
            )));
        }
        let id = self.insert_entry(spec.name.clone(), spec.path.clone());
        let info = RdpShareInfo {
            device_id: id,
            unc_path: format!(r"\\tsclient\{}", spec.name),
            name: spec.name,
            local_path: spec.path.display().to_string(),
            status: RdpShareStatus::Pending,
        };
        Ok((id, info))
    }

    pub fn find_by_name(&self, name: &str) -> Option<u32> {
        self.drives
            .iter()
            .find(|(_, d)| d.name.eq_ignore_ascii_case(name))
            .map(|(id, _)| *id)
    }

    pub fn list_infos(&self) -> Vec<RdpShareInfo> {
        let mut out: Vec<RdpShareInfo> = self
            .drives
            .iter()
            .map(|(&device_id, d)| RdpShareInfo {
                device_id,
                unc_path: format!(r"\\tsclient\{}", d.name),
                name: d.name.clone(),
                local_path: d.local_path.display().to_string(),
                status: d.status.clone(),
            })
            .collect();
        out.sort_by_key(|s| s.device_id);
        out
    }

    pub fn share_status(&self, device_id: u32) -> Option<RdpShareStatus> {
        self.drives.get(&device_id).map(|d| d.status.clone())
    }

    pub fn remove_entry(&mut self, device_id: u32) -> Option<RdpShareInfo> {
        let removed = self.drives.remove(&device_id).map(|d| RdpShareInfo {
            device_id,
            unc_path: format!(r"\\tsclient\{}", d.name),
            name: d.name,
            local_path: d.local_path.display().to_string(),
            status: d.status,
        });
        if removed.is_some() {
            self.notify.notify_waiters();
        }
        removed
    }

    pub fn channel_seen(&self) -> bool {
        self.channel_seen
    }
}

/// Multi-drive RDPDR backend routing IRPs to per-share sandboxed `NixRdpdrBackend`s.
#[derive(Debug)]
pub struct MultiDriveRdpdrBackend {
    registry: Arc<Mutex<RdpdrShareRegistry>>,
}

impl_as_any!(MultiDriveRdpdrBackend);

impl MultiDriveRdpdrBackend {
    pub fn new(registry: Arc<Mutex<RdpdrShareRegistry>>) -> Self {
        Self { registry }
    }
}

impl RdpdrBackend for MultiDriveRdpdrBackend {
    fn reset(&mut self) -> PduResult<()> {
        if let Ok(mut reg) = self.registry.lock() {
            for entry in reg.drives.values_mut() {
                entry.status = RdpShareStatus::Pending;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                entry.backend.reset()?;
            }
        }
        Ok(())
    }

    fn restore_drive(&mut self, _device_id: u32) -> PduResult<()> {
        Ok(())
    }

    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        let ok = self
            .registry
            .lock()
            .map(|reg| reg.drives.contains_key(&device_id))
            .unwrap_or(false);
        if ok {
            Ok(())
        } else {
            Err(ironrdp_pdu::pdu_other_err!(
                "device_id not registered in MultiDriveRdpdrBackend"
            ))
        }
    }

    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        if let Ok(mut reg) = self.registry.lock() {
            if let Some(entry) = reg.drives.get_mut(&device_id) {
                if matches!(entry.status, RdpShareStatus::Rejected { .. }) {
                    // Keep Rejected status visible to callers (e.g. wait_share_ready / share list)
                    // until explicitly removed via ShareRemove, while releasing any open handles.
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let _ = entry.backend.reset();
                    reg.notify.notify_waiters();
                    return Ok(Vec::new());
                }
            }
            reg.drives.remove(&device_id);
            reg.notify.notify_waiters();
        }
        Ok(Vec::new())
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        if let Ok(mut reg) = self.registry.lock() {
            reg.channel_seen = true;
            if let Some(entry) = reg.drives.get_mut(&pdu.device_id) {
                entry.status = if pdu.result_code == NtStatus::SUCCESS {
                    RdpShareStatus::Active
                } else {
                    RdpShareStatus::Rejected {
                        status_code: pdu.result_code.into(),
                    }
                };
            }
            reg.notify.notify_waiters();
        }
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let dev_id = server_drive_io_device_id(&req);

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut reg = self
                .registry
                .lock()
                .map_err(|_| ironrdp_pdu::pdu_other_err!("RDPDR registry lock poisoned"))?;
            reg.channel_seen = true;
            if let Some(entry) = reg.drives.get_mut(&dev_id) {
                return entry.backend.handle_drive_io_request(req);
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = dev_id;

        Ok(Vec::new())
    }

    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        let dev_id = req.request.header.device_id;

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut reg = self
                .registry
                .lock()
                .map_err(|_| ironrdp_pdu::pdu_other_err!("RDPDR registry lock poisoned"))?;
            reg.channel_seen = true;
            if let Some(entry) = reg.drives.get_mut(&dev_id) {
                return entry.backend.handle_drive_device_control(req);
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = dev_id;

        Ok(Vec::new())
    }
}

fn server_drive_io_header(req: &ServerDriveIoRequest) -> DeviceIoRequest {
    match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveQueryInformationRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::DeviceCloseRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(r) => {
            r.device_io_request.clone()
        }
        ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(r) => {
            r.device_io_request.clone()
        }
        ServerDriveIoRequest::DeviceControlRequest(r) => r.header.clone(),
        ServerDriveIoRequest::DeviceReadRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::DeviceWriteRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::DeviceFlushBuffersRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveLockControlRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveQuerySecurityRequest(r) => r.device_io_request.clone(),
        ServerDriveIoRequest::ServerDriveSetSecurityRequest(r) => r.device_io_request.clone(),
    }
}

fn server_drive_io_device_id(req: &ServerDriveIoRequest) -> u32 {
    server_drive_io_header(req).device_id
}

// ---------------------------------------------------------------------------
// CLIPRDR Headless Clipboard Text & File Transfer Backend (MS-RDPECLIP)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StagedLocalFile {
    pub local_path: PathBuf,
    pub descriptor: FileDescriptor,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug)]
pub enum ClipEvent {
    Ready,
    RequestInitialFormatList,
    RemoteFormatsChanged(Vec<ClipboardFormat>),
    FormatDataRequest(FormatDataRequest),
    FormatDataResponse {
        is_error: bool,
        data: Vec<u8>,
    },
    RemoteFileList {
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
    },
    FileContentsRequest(FileContentsRequest),
    FileContentsResponse {
        stream_id: u32,
        is_error: bool,
        data: Vec<u8>,
    },
}

#[derive(Debug)]
pub struct UicCliprdrBackend {
    tx: mpsc::UnboundedSender<ClipEvent>,
    temp_dir: String,
    started_at: Instant,
    negotiated_caps: ClipboardGeneralCapabilityFlags,
}

impl_as_any!(UicCliprdrBackend);

impl UicCliprdrBackend {
    pub fn new(tx: mpsc::UnboundedSender<ClipEvent>) -> Self {
        let temp_dir = std::env::temp_dir().to_string_lossy().into_owned();
        Self {
            tx,
            temp_dir,
            started_at: Instant::now(),
            negotiated_caps: ClipboardGeneralCapabilityFlags::empty(),
        }
    }
}

impl CliprdrBackend for UicCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        &self.temp_dir
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        let _ = self.tx.send(ClipEvent::Ready);
    }

    fn on_request_format_list(&mut self) {
        let _ = self.tx.send(ClipEvent::RequestInitialFormatList);
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        self.negotiated_caps = capabilities;
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let _ = self
            .tx
            .send(ClipEvent::RemoteFormatsChanged(available_formats.to_vec()));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let _ = self.tx.send(ClipEvent::FormatDataRequest(request));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let _ = self.tx.send(ClipEvent::FormatDataResponse {
            is_error: response.is_error(),
            data: response.data().to_vec(),
        });
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let _ = self.tx.send(ClipEvent::FileContentsRequest(request));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let _ = self.tx.send(ClipEvent::FileContentsResponse {
            stream_id: response.stream_id(),
            is_error: response.is_error(),
            data: response.data().to_vec(),
        });
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        let _ = self.tx.send(ClipEvent::RemoteFileList {
            files: files.to_vec(),
            clip_data_id,
        });
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn elapsed_ms(&self, since: u64) -> u64 {
        self.now_ms().saturating_sub(since)
    }
}

/// Decodes a `CLIPRDR_FORMAT_DATA_RESPONSE` text payload for `CF_UNICODETEXT` or `CF_TEXT`.
pub fn decode_clipboard_text(format: ClipboardFormatId, data: &[u8]) -> Result<String> {
    let resp = FormatDataResponse::new_data(data);
    if format == ClipboardFormatId::CF_UNICODETEXT {
        resp.to_unicode_string()
            .map_err(|e| UicError::Rdp(format!("failed to decode CF_UNICODETEXT clipboard: {e}")))
    } else {
        resp.to_string()
            .map_err(|e| UicError::Rdp(format!("failed to decode CF_TEXT clipboard: {e}")))
    }
}

/// Builds a `FormatDataResponse` for local text clipboard requests (`CF_UNICODETEXT` / `CF_TEXT`).
pub fn encode_local_text_response(
    format: ClipboardFormatId,
    local_text: Option<&str>,
) -> OwnedFormatDataResponse {
    let Some(text) = local_text else {
        return OwnedFormatDataResponse::new_error();
    };
    if format == ClipboardFormatId::CF_UNICODETEXT {
        OwnedFormatDataResponse::new_unicode_string(text)
    } else if format == ClipboardFormatId::CF_TEXT {
        OwnedFormatDataResponse::new_string(text)
    } else {
        OwnedFormatDataResponse::new_error()
    }
}

/// Serves an incoming `FileContentsRequest` (SIZE or RANGE) from our staged local files.
pub fn handle_staged_file_contents_request(
    staged: &[StagedLocalFile],
    req: &FileContentsRequest,
) -> FileContentsResponse<'static> {
    let Ok(idx) = usize::try_from(req.index) else {
        return FileContentsResponse::new_error(req.stream_id);
    };
    let Some(entry) = staged.get(idx) else {
        return FileContentsResponse::new_error(req.stream_id);
    };

    if req.flags.contains(FileContentsFlags::SIZE) {
        let size = std::fs::metadata(&entry.local_path)
            .map(|m| m.len())
            .unwrap_or(entry.size);
        return FileContentsResponse::new_size_response(req.stream_id, size);
    }

    if req.flags.contains(FileContentsFlags::RANGE) {
        if entry.is_dir {
            return FileContentsResponse::new_data_response(req.stream_id, Vec::new());
        }
        let Ok(mut f) = std::fs::File::open(&entry.local_path) else {
            return FileContentsResponse::new_error(req.stream_id);
        };
        if f.seek(SeekFrom::Start(req.position)).is_err() {
            return FileContentsResponse::new_error(req.stream_id);
        }
        let to_read = (req.requested_size as usize).min(4 * 1024 * 1024);
        let mut buf = vec![0u8; to_read];
        let mut filled = 0usize;
        while filled < to_read {
            match f.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return FileContentsResponse::new_error(req.stream_id),
            }
        }
        buf.truncate(filled);
        return FileContentsResponse::new_data_response(req.stream_id, buf);
    }

    FileContentsResponse::new_error(req.stream_id)
}

/// Finds the dynamic `ClipboardFormatId` for `FileGroupDescriptorW` in an offered remote format list.
pub fn find_file_list_format_id(formats: &[ClipboardFormat]) -> Option<ClipboardFormatId> {
    formats.iter().find_map(|f| {
        f.name
            .as_ref()
            .filter(|n| n.value().eq_ignore_ascii_case(ClipboardFormatName::FILE_LIST.value()))
            .map(|_| f.id)
    })
}

/// Finds the preferred text format (`CF_UNICODETEXT` first, then `CF_TEXT`) in offered formats.
pub fn find_text_format_id(formats: &[ClipboardFormat]) -> Option<ClipboardFormatId> {
    if formats
        .iter()
        .any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT)
    {
        return Some(ClipboardFormatId::CF_UNICODETEXT);
    }
    if formats.iter().any(|f| f.id == ClipboardFormatId::CF_TEXT) {
        return Some(ClipboardFormatId::CF_TEXT);
    }
    None
}

/// Safely joins a remote clipboard file's `(relative_path, name)` beneath `base_dir`,
/// rejecting path traversal (`..`), rooted paths, NUL bytes, and reserved Windows device names.
pub fn resolve_safe_dest_path(
    base_dir: &Path,
    relative_path: Option<&str>,
    name: &str,
) -> Result<PathBuf> {
    let mut out = base_dir.to_path_buf();

    if let Some(rel) = relative_path {
        for seg in rel.split(['\\', '/']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            validate_safe_segment(seg)?;
            out.push(seg);
        }
    }

    if name.is_empty() || name.contains(['\\', '/', '\0']) {
        return Err(UicError::Rdp(format!(
            "unsafe remote clipboard filename: '{name}'"
        )));
    }
    validate_safe_segment(name)?;
    out.push(name);
    Ok(out)
}

fn validate_safe_segment(seg: &str) -> Result<()> {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\0') {
        return Err(UicError::Rdp(format!(
            "unsafe path segment in remote file transfer: '{seg}'"
        )));
    }
    if ironrdp_cliprdr::is_windows_device_name(seg) {
        return Err(UicError::Rdp(format!(
            "refusing Windows reserved device name in remote file transfer: '{seg}'"
        )));
    }
    let mut comps = Path::new(seg).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(UicError::Rdp(format!(
            "unsafe path segment in remote file transfer: '{seg}'"
        ))),
    }
}

/// Converts a Unix timestamp into Windows FILETIME (100ns ticks since 1601-01-01).
fn system_time_to_filetime(t: SystemTime) -> Option<u64> {
    const UNIX_EPOCH_IN_FILETIME: u64 = 116_444_736_000_000_000;
    let dur = t.duration_since(UNIX_EPOCH).ok()?;
    let ticks = dur.as_secs().checked_mul(10_000_000)? + u64::from(dur.subsec_nanos() / 100);
    ticks.checked_add(UNIX_EPOCH_IN_FILETIME)
}

/// Collects local file/directory paths into CLIPRDR [`FileDescriptor`]s and backing [`StagedLocalFile`]s.
pub fn collect_staged_files(paths: &[PathBuf]) -> Result<Vec<StagedLocalFile>> {
    if paths.is_empty() {
        return Err(UicError::Config(
            "provide at least one local file or directory to stage".into(),
        ));
    }

    let mut out = Vec::new();
    for raw in paths {
        let canonical = std::fs::canonicalize(raw).map_err(|e| {
            UicError::Config(format!("cannot read local path '{}': {e}", raw.display()))
        })?;
        let root_name = canonical
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                UicError::Config(format!(
                    "local path '{}' has invalid UTF-8 filename",
                    canonical.display()
                ))
            })?
            .to_string();
        collect_recursive(&canonical, None, &root_name, &mut out)?;
    }
    Ok(out)
}

fn collect_recursive(
    path: &Path,
    rel_dir: Option<&str>,
    name: &str,
    out: &mut Vec<StagedLocalFile>,
) -> Result<()> {
    let meta = std::fs::metadata(path)?;
    let is_dir = meta.is_dir();
    let size = if is_dir { 0 } else { meta.len() };
    let attrs = if is_dir {
        ClipboardFileAttributes::DIRECTORY
    } else {
        ClipboardFileAttributes::ARCHIVE
    };

    let mut desc = FileDescriptor::new(name)
        .with_attributes(attrs)
        .with_file_size(size);
    if let Some(rel) = rel_dir {
        desc = desc.with_relative_path(rel);
    }
    if let Ok(mtime) = meta.modified() {
        if let Some(ft) = system_time_to_filetime(mtime) {
            desc = desc.with_last_write_time(ft);
        }
    }

    out.push(StagedLocalFile {
        local_path: path.to_path_buf(),
        descriptor: desc,
        is_dir,
        size,
    });

    if is_dir {
        let child_rel = match rel_dir {
            Some(r) => format!("{r}\\{name}"),
            None => name.to_string(),
        };
        let mut entries: Vec<_> = std::fs::read_dir(path)?
            .filter_map(std::result::Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let child_path = entry.path();
            let Some(child_name) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            collect_recursive(&child_path, Some(&child_rel), &child_name, out)?;
        }
    }
    Ok(())
}

pub fn descriptor_to_clipboard_file(index: usize, d: &FileDescriptor) -> RdpClipboardFile {
    let is_dir = d
        .attributes
        .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
    RdpClipboardFile {
        index,
        name: d.name.clone(),
        relative_path: d.relative_path.clone(),
        size: d.file_size,
        is_dir,
    }
}

/// Escapes a string for a single-quoted PowerShell literal (`'` -> `''`).
pub fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_share_specs_and_sanitizes_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let raw_dir = tmp.path().to_str().unwrap();

        let spec = parse_share_spec(raw_dir).unwrap();
        assert_eq!(spec.path, std::fs::canonicalize(tmp.path()).unwrap());
        assert!(!spec.name.is_empty());

        let named = parse_share_spec(&format!("my_share={raw_dir}")).unwrap();
        assert_eq!(named.name, "my_share");
        assert_eq!(named.path, std::fs::canonicalize(tmp.path()).unwrap());

        assert!(parse_share_spec("/definitely/nonexistent/uic_share_path").is_err());
        assert_eq!(sanitize_share_name("My Share!").unwrap(), "My_Share_");
    }

    #[test]
    fn resolves_safe_dest_paths_and_blocks_traversal() {
        let base = Path::new("/tmp/uic-dl");
        assert_eq!(
            resolve_safe_dest_path(base, None, "report.xlsx").unwrap(),
            PathBuf::from("/tmp/uic-dl/report.xlsx")
        );
        assert_eq!(
            resolve_safe_dest_path(base, Some(r"AXIOM\BANKSIDE"), "estimate.pdf").unwrap(),
            PathBuf::from("/tmp/uic-dl/AXIOM/BANKSIDE/estimate.pdf")
        );
        assert!(resolve_safe_dest_path(base, Some(r"..\escape"), "a.txt").is_err());
        assert!(resolve_safe_dest_path(base, None, "..").is_err());
        assert!(resolve_safe_dest_path(base, None, "CON").is_err());
        assert!(resolve_safe_dest_path(base, None, "sub/file.txt").is_err());
    }

    #[test]
    fn collects_staged_files_recursively_and_serves_ranges() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sub = tmp.path().join("docs");
        std::fs::create_dir(&sub).unwrap();
        let f1 = sub.join("hello.txt");
        std::fs::write(&f1, b"Hello, RDP clipboard!").unwrap();

        let staged = collect_staged_files(&[sub]).unwrap();
        assert_eq!(staged.len(), 2);
        assert!(staged[0].is_dir);
        assert_eq!(staged[0].descriptor.name, "docs");
        assert!(!staged[1].is_dir);
        assert_eq!(staged[1].descriptor.name, "hello.txt");
        assert_eq!(staged[1].descriptor.relative_path.as_deref(), Some("docs"));
        assert_eq!(staged[1].size, 21);

        let size_req = FileContentsRequest {
            stream_id: 7,
            index: 1,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        };
        let size_resp = handle_staged_file_contents_request(&staged, &size_req);
        assert!(!size_resp.is_error());
        assert_eq!(size_resp.data_as_size().unwrap(), 21);

        let range_req = FileContentsRequest {
            stream_id: 8,
            index: 1,
            flags: FileContentsFlags::RANGE,
            position: 7,
            requested_size: 3,
            data_id: None,
        };
        let range_resp = handle_staged_file_contents_request(&staged, &range_req);
        assert!(!range_resp.is_error());
        assert_eq!(range_resp.data(), b"RDP");
    }
}
