pub mod helpers;

pub mod boot;
pub mod config;
pub mod console;
pub mod disk;
pub mod instance_info;
pub mod lifecycle;
// Not implemented yet.
// pub mod live_upgrade;
pub mod logger;
pub mod machine;
pub mod snapshot;

use api_macros::define_schema;

use crate::helpers::op_mode;
#[cfg(feature = "request")]
pub use crate::helpers::reply::ReplyToken;
pub use crate::helpers::result::{ApiError, ApiErrorKind, ApiResult};

#[cfg(feature = "request")]
pub type VmmRequest = VmmOp<op_mode::Request>;
pub type VmmCommand = VmmOp<op_mode::Command>;

pub trait RawVmmOp {
    type Response;

    #[cfg(feature = "request")]
    fn into_vmm_request(self) -> (VmmRequest, oneshot::Receiver<Self::Response>);
    fn into_vmm_command(self) -> VmmCommand;
}

define_schema! {
    VmmOp {
        lifecycle::BuildVm -> ApiResult<()> {
            route: POST /v1/build-vm;
        }
        lifecycle::StartVm -> ApiResult<()> {
            route: POST /v1/start-vm;
        }
        lifecycle::PauseVm -> ApiResult<()> {
            route: POST /v1/pause-vm;
        }
        lifecycle::ResumeVm -> ApiResult<()> {
            route: POST /v1/resume-vm;
        }
        lifecycle::PressPowerButton -> ApiResult<()> {
            route: POST /v1/press-power-button;
        }
        lifecycle::PowerOffVm -> ApiResult<()> {
            route: POST /v1/power-off-vm;
        }
        lifecycle::ShutdownVmm -> ApiResult<()> {
            route: POST /v1/shutdown-vmm;
        }
        instance_info::GetInstanceInfo -> ApiResult<instance_info::InstanceInfo> {
            route: GET /v1/;
        }
        logger::UpdateLogger -> ApiResult<()> {
            route: PATCH /v1/logger;
        }
        machine::SetCpus -> ApiResult<()> {
            config: ".machine.cpus";
            route: PUT /v1/cpus;
        }
        machine::SetMemoryMib -> ApiResult<()> {
            config: ".machine.memory_mib";
            route: PUT /v1/memory-mib;
        }
        boot::SetBoot -> ApiResult<()> {
            config: ".machine.boot";
            route: PUT /v1/boot;
        }
        disk::AddDisk -> ApiResult<()> {
            config: ".machine.disks[]";
            route: POST /v1/disks;
        }
        console::SetSerial -> ApiResult<()> {
            config: ".machine.serial";
            route: PUT /v1/serial;
        }
        console::AddVirtioConsole -> ApiResult<()> {
            config: ".machine.virtio_consoles[]";
            route: POST /v1/virtio-consoles;
        }
        console::SetConsole -> ApiResult<()> {
            config: ".machine.console";
            route: PUT /v1/console;
        }
        snapshot::SaveSnapshot -> ApiResult<()> {
            route: POST /v1/save-snapshot;
        }
        // The commands of a config file are sent in this order. After all those that configure a VM,
        // restoring is refused, and the guest never runs. Before them, one of them would be refused,
        // and the VMM would give up on a guest that already writes to its disks.
        snapshot::RestoreVm -> ApiResult<()> {
            config: ".restore";
            route: POST /v1/restore-vm;
        }
        // Not implemented yet.
        // live_upgrade::HandoverState -> ApiResult<live_upgrade::LiveUpgradeState> {
        //     route: POST /v1/live-upgrade/handover-state;
        //     fd_in: resp;
        // }
    }
}
