pub mod browser;
pub mod cdp;
pub mod decisions;
pub mod dom;
pub mod error;
pub mod olo;
pub mod rdp;
pub mod rdp_transfer;
pub mod recipe;
pub mod session;
pub mod tasks;
pub mod vision;
pub mod vnc;

pub use browser::{BrowserConfig, BrowserHandle, DevToolsActivePort};
pub use cdp::{CdpClient, PageInfo, PageTarget};
pub use decisions::DecisionsClient;
pub use error::{Result, UicError};
pub use olo::{OloAssertOutcome, OloChoiceOutcome, OloClickOutcome, OloClient, OloInvokeOutcome};
pub use rdp::{
    RdpAssertOutcome, RdpChoiceOutcome, RdpClickOutcome, RdpClient, RdpConfig, RdpMouseButton,
    RdpSecurity,
};
pub use rdp_transfer::{
    RdpClipboardDownloadOutcome, RdpClipboardFile, RdpShareInfo, RdpShareSpec, RdpShareStatus,
    RdpTransferOutcome, RdpTransferredFile,
};
pub use recipe::{Recipe, RecipeReport, RecipeStep};
pub use session::{
    SessionBackend, SessionEnvelope, SessionError, SessionKind, SessionMetadata, SessionRequest,
    SessionResponse, SessionStatus,
};
pub use tasks::{AssertOutcome, ChoiceOutcome, StepTiming, TaskConfig, TaskOutcome, TaskRunner};
pub use vnc::{VncAssertOutcome, VncChoiceOutcome, VncClickOutcome, VncClient};

/// High-level session bundling a Chrome browser handle and Gemini Decisions API client.
pub struct UicSession {
    pub browser: BrowserHandle,
    pub decisions: DecisionsClient,
    pub task_config: TaskConfig,
}

impl UicSession {
    pub async fn start(
        browser_cfg: BrowserConfig,
        decisions: DecisionsClient,
        task_config: TaskConfig,
    ) -> Result<Self> {
        let browser = BrowserHandle::connect_or_launch(browser_cfg).await?;
        Ok(Self {
            browser,
            decisions,
            task_config,
        })
    }

    pub fn runner(&self) -> TaskRunner<'_> {
        TaskRunner::new(&self.browser.cdp, &self.decisions, self.task_config.clone())
    }
}
