use std::error::Error;

use api::logger::LoggerConfig;

use crate::KvmContext;
use crate::vmm_server::HostSignals;

pub(crate) type UpdateLoggerFn = fn(LoggerConfig) -> Result<(), Box<dyn Error + Send + Sync>>;

pub struct ProcessContext {
    pub id: String,
    pub version: String,
    pub kvm_ctx: KvmContext,
    pub update_logger: UpdateLoggerFn,
    /// Host termination signals the shell receives, each one a stop cause.
    pub signals: HostSignals,
}
