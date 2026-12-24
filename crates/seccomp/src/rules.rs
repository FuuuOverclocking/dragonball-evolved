use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use seccompiler::{BackendError, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};

/// The system calls a thread may use. All others break the rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules(BTreeMap<libc::c_long, Allowed>);

/// When a system call is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Allowed {
    Always,
    /// If all arguments in one of these are as they say. The kernel tries them in this order.
    If(Vec<Vec<Arg>>),
}

/// What an argument has to be.
///
/// Only its low 32 bits count, which is all there is to an `int`. A filter cannot look at what a
/// pointer points to, so there is no use in comparing those.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arg {
    index: u8,
    mask: u32,
    value: u32,
}

impl Arg {
    /// The argument at `index`, counted from 0, is `value`.
    pub const fn is(index: u8, value: u32) -> Self {
        Self {
            index,
            mask: u32::MAX,
            value,
        }
    }

    /// The argument at `index`, counted from 0, has none of `bits`.
    pub const fn lacks(index: u8, bits: u32) -> Self {
        Self {
            index,
            mask: bits,
            value: 0,
        }
    }

    fn compile(self) -> Result<SeccompCondition, BackendError> {
        let Self { index, mask, value } = self;
        let op = SeccompCmpOp::MaskedEq(mask.into());
        SeccompCondition::new(index, SeccompCmpArgLen::Dword, op, value.into())
    }
}

impl Rules {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allows `syscalls` whatever their arguments are.
    pub fn allow(mut self, syscalls: impl IntoIterator<Item = libc::c_long>) -> Self {
        for syscall in syscalls {
            self.add(syscall, Allowed::Always);
        }
        self
    }

    /// Allows `syscall` if all of `args` are as they say. Further calls add alternatives.
    pub fn allow_if(mut self, syscall: libc::c_long, args: impl Into<Vec<Arg>>) -> Self {
        self.add(syscall, Allowed::If(vec![args.into()]));
        self
    }

    /// Allows what either allows.
    pub fn or(mut self, other: Self) -> Self {
        for (syscall, allowed) in other.0 {
            self.add(syscall, allowed);
        }
        self
    }

    fn add(&mut self, syscall: libc::c_long, allowed: Allowed) {
        match self.0.entry(syscall) {
            Entry::Vacant(entry) => {
                entry.insert(allowed);
            }
            Entry::Occupied(mut entry) => match (entry.get_mut(), allowed) {
                (Allowed::If(alternatives), Allowed::If(more)) => {
                    for args in more {
                        if !alternatives.contains(&args) {
                            alternatives.push(args);
                        }
                    }
                }
                (before, Allowed::Always) => *before = Allowed::Always,
                (Allowed::Always, Allowed::If(_)) => {}
            },
        }
    }

    pub(crate) fn compile(self) -> Result<BTreeMap<i64, Vec<SeccompRule>>, BackendError> {
        let compile_args = |args: Vec<Arg>| {
            let conditions: Result<_, _> = args.into_iter().map(Arg::compile).collect();
            SeccompRule::new(conditions?)
        };
        self.0
            .into_iter()
            .map(|(syscall, allowed)| match allowed {
                Allowed::Always => Ok((syscall, vec![])),
                Allowed::If(alternatives) => {
                    let rules: Result<_, _> = alternatives.into_iter().map(compile_args).collect();
                    Ok((syscall, rules?))
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Arg = Arg::is(0, 1);
    const TWO: Arg = Arg::is(0, 2);

    #[test]
    fn combined_rules_allow_what_either_allows() {
        let one = Rules::new().allow_if(libc::SYS_fcntl, [ONE]);
        let two = Rules::new().allow_if(libc::SYS_fcntl, [TWO]);
        let any = Rules::new().allow([libc::SYS_fcntl]);

        let both = one
            .clone()
            .allow_if(libc::SYS_fcntl, [TWO])
            .allow_if(libc::SYS_fcntl, [ONE]);
        assert_eq!(one.clone().or(two.clone()), both);
        assert_eq!(both.clone().or(two), both);
        assert_eq!(any.clone().or(one.clone()), any);
        assert_eq!(one.or(any.clone()), any);
        assert_eq!(any.clone().or(Rules::new()), any);
    }
}
