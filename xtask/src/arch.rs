use crate::elf::{ElfClass, ElfTarget};

const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

/// Linux CPU architectures the host package ships for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Arch {
    #[default]
    X86_64,
    Aarch64,
}

impl Arch {
    pub const ALL: [Arch; 2] = [Arch::X86_64, Arch::Aarch64];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "x86_64" => Some(Self::X86_64),
            "aarch64" => Some(Self::Aarch64),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    pub fn musl_target(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-unknown-linux-musl",
            Self::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }

    pub fn loader_zig_target(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-linux-gnu.2.36",
            Self::Aarch64 => "aarch64-linux-gnu.2.36",
        }
    }

    pub fn elf_target(self) -> ElfTarget {
        let machine = match self {
            Self::X86_64 => EM_X86_64,
            Self::Aarch64 => EM_AARCH64,
        };
        ElfTarget {
            class: ElfClass::Elf64,
            machine,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_arch_back_from_its_name() {
        for arch in Arch::ALL {
            assert_eq!(Arch::parse(arch.name()), Some(arch));
        }
        assert_eq!(Arch::parse("arm64"), None);
    }
}
