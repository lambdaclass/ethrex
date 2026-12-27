use crate::{
    errors::{ContextResult, VMError},
    hooks::{L2Hook, backup_hook::BackupHook},
    vm::{VM, VMType},
};

pub trait Hook {
    fn prepare_execution(&mut self, vm: &mut VM<'_>) -> Result<(), VMError>;

    fn finalize_execution(
        &mut self,
        vm: &mut VM<'_>,
        report: &mut ContextResult,
    ) -> Result<(), VMError>;

    /// True iff this hook reads the top-level call-frame backup (`db.tx_backup`) in
    /// `finalize_execution`. Drives `VM::preserve_top_level_backup`: when any installed hook
    /// returns true, the backup is deep-cloned (not moved out) on the revert / invalid-tx paths
    /// so the hook still sees it. Defaults to false; only `BackupHook` overrides it.
    fn reads_top_level_backup(&self) -> bool {
        false
    }
}

/// Static-dispatch hook set replacing `Vec<Rc<RefCell<dyn Hook>>>`.
/// On L1 (`VmHooks::L1`), this performs zero heap allocations per transaction.
pub enum VmHooks {
    Empty,
    L1,
    L1WithBackup(Box<BackupHook>),
    L2(Box<(L2Hook, BackupHook)>),
}

impl VmHooks {
    #[inline]
    pub fn from_vm_type(vm_type: &VMType) -> Self {
        match vm_type {
            VMType::L1 => Self::L1,
            VMType::L2(fee_config) => {
                Self::L2(Box::new((L2Hook::new(*fee_config), BackupHook::default())))
            }
        }
    }

    #[inline]
    pub fn reads_top_level_backup(&self) -> bool {
        matches!(self, Self::L1WithBackup(_) | Self::L2(_))
    }

    #[inline]
    pub fn enable_backup(&mut self) {
        match self {
            Self::L1 | Self::Empty => *self = Self::L1WithBackup(Box::default()),
            Self::L1WithBackup(_) | Self::L2(_) => {}
        }
    }
}
