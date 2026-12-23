//! Decoding a function's prologue so a detour can move it.
//!
//! A detour puts a jump over the first instructions of a function and keeps
//! them, to run as the function did, in a copy elsewhere. The bytes cannot
//! simply be copied: an instruction that names a place relative to itself
//! (a RIP-relative operand, a relative branch or call) aims at the wrong
//! place from the copy, and one that names the stack names different bytes
//! when the copy is reached by a call rather than a jump. [`Prologue`]
//! decodes whole instructions up to a minimum length and says, instruction
//! by instruction, what must change: nothing (copied as it is), a 32-bit
//! RIP-relative field, a stack displacement, or a relative branch.
//!
//! What it will not move it refuses, with the offset of the instruction:
//! indirect branches, returns, instructions that build or restore a frame
//! pointer (`mov rbp, rsp`, `enter`, `leave`, `[rbp+..]` operands), stack
//! alignment (`and rsp, ..`), and stack operands whose displacement has no
//! room to be rebased. A caller that finds a prologue refused must not
//! patch: a copy of it would not do what the function did.

use std::ops::Range;

use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory, Mnemonic, OpAccess,
    OpKind, Register,
};

/// The most bytes a prologue may span.
pub const MAX_LEN: usize = 32;

/// How much deeper a stack operand is when the copy is reached by a call: the
/// call's return address lies below it.
const CALL_DEPTH: i64 = 8;

/// How the copy of a prologue is reached, which decides what a stack operand
/// means in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// A jump: the stack is as the title left it, and operands keep their
    /// displacements.
    Jump,
    /// A call: a return address lies below, so the copy's `rsp` is eight less
    /// than the title's and every stack displacement grows by eight.
    Call,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrologueError {
    #[error("a prologue spans at most {MAX_LEN} bytes, not {0}")]
    TooLong(usize),
    #[error("no whole instruction at prologue+{0:#x}")]
    Undecodable(usize),
    #[error("the instruction at prologue+{at:#x} ({what}) cannot be moved")]
    Unsupported { at: usize, what: &'static str },
    #[error("the code at prologue+{0:#x} branches into the prologue")]
    BranchInto(usize),
    #[error("a moved instruction is out of reach of {0:#x}")]
    Reach(usize),
}

/// What must change in one instruction when it is moved.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// Copied as it is.
    Raw,
    /// A 32-bit RIP-relative displacement at `field` (in the instruction),
    /// aiming at `aimed`.
    Rip { field: usize, aimed: usize },
    /// A stack displacement of `size` bytes at `field`, read as `value`.
    Stack { field: usize, size: usize, value: i64 },
    /// A direct relative jump.
    Jmp { aimed: usize },
    /// A direct relative conditional jump, `cc` its condition (0..16).
    Jcc { cc: u8, aimed: usize },
    /// A direct relative call.
    Call { aimed: usize },
}

/// One decoded instruction of a prologue.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Moved {
    /// The instruction as the title has it.
    bytes: Vec<u8>,
    step: Step,
}

/// A function's prologue, decoded: what to move and how to move it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prologue {
    reach: Range<usize>,
    len: usize,
    steps: Vec<Moved>,
}

impl Prologue {
    /// Decodes the prologue at `code` (the function's first bytes, which
    /// start at `target`) up to `minimum` bytes, moving it as code reached
    /// by `entry`. `code` may go on past the prologue (to the end of the
    /// function): then no branch of it may enter the moved bytes but at
    /// their first.
    pub fn decode(
        target: usize,
        code: &[u8],
        minimum: usize,
        entry: Entry,
    ) -> Result<Self, PrologueError> {
        let mut decoder = Decoder::with_ip(64, code, target as u64, DecoderOptions::NONE);
        let mut steps = Vec::new();
        let mut reach = target..target + 1;
        while decoder.position() < minimum.max(1) {
            let at = decoder.position();
            if at >= MAX_LEN {
                return Err(PrologueError::TooLong(at));
            }
            let ins = decoder.decode();
            if ins.is_invalid() {
                return Err(PrologueError::Undecodable(at));
            }
            if decoder.position() > MAX_LEN {
                return Err(PrologueError::TooLong(decoder.position()));
            }
            let bytes = &code[at..decoder.position()];
            let step = classify(&ins, &decoder, bytes, at, entry)?;
            match step {
                Step::Rip { aimed, .. } => {
                    reach.start = reach.start.min(aimed);
                    reach.end = reach.end.max(aimed.saturating_add(4));
                }
                Step::Jmp { aimed } | Step::Jcc { aimed, .. } | Step::Call { aimed } => {
                    reach.start = reach.start.min(aimed);
                    reach.end = reach.end.max(aimed.saturating_add(1));
                }
                Step::Raw | Step::Stack { .. } => {}
            }
            steps.push(Moved { bytes: bytes.to_vec(), step });
        }
        let len = decoder.position();
        reach.start = reach.start.min(target);
        reach.end = reach.end.max(target + len);
        // The moved bytes start a function: nothing may enter them but at
        // their first byte.
        while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
                break;
            }
            if matches!(
                ins.op0_kind(),
                OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
            ) {
                let to = ins.near_branch_target() as usize;
                if to > target && to < target + len {
                    return Err(PrologueError::BranchInto(to - target));
                }
            }
        }
        Ok(Self { reach, len, steps })
    }

    /// The bytes of the function the prologue spans: a jump of five bytes or
    /// more covers exactly these, no more.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the prologue is empty (it is not: a prologue has an
    /// instruction at least).
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The addresses the moved copy may name: the prologue's own range, the
    /// places its RIP-relative operands aim at, and its branches' targets. A
    /// copy laid down within reach of all of them needs no absolute jump.
    pub fn reach(&self) -> Range<usize> {
        self.reach.clone()
    }

    /// Whether the prologue holds a direct call.
    pub fn calls(&self) -> bool {
        self.steps.iter().any(|moved| matches!(moved.step, Step::Call { .. }))
    }

    /// Writes the moved prologue at `base`, adjusting what the move changes.
    pub fn emit(&self, base: usize, out: &mut Vec<u8>) -> Result<(), PrologueError> {
        for moved in &self.steps {
            let start = out.len();
            let ip = base.checked_add(start).ok_or(PrologueError::Reach(base))?;
            let next = ip.checked_add(moved.bytes.len()).ok_or(PrologueError::Reach(base))?;
            match moved.step {
                Step::Raw => out.extend_from_slice(&moved.bytes),
                Step::Rip { field, aimed } => {
                    out.extend_from_slice(&moved.bytes);
                    let new = i32::try_from(aimed as i64 - next as i64)
                        .map_err(|_| PrologueError::Reach(aimed))?;
                    out[start + field..start + field + 4].copy_from_slice(&new.to_le_bytes());
                }
                Step::Stack { field, size, value } => {
                    out.extend_from_slice(&moved.bytes);
                    let new = value + CALL_DEPTH;
                    match size {
                        1 => {
                            let new = i8::try_from(new)
                                .map_err(|_| PrologueError::Unsupported {
                                    at: field,
                                    what: "a stack displacement with no room to be rebased",
                                })?;
                            out[start + field] = new as u8;
                        }
                        4 => {
                            let new = i32::try_from(new)
                                .map_err(|_| PrologueError::Unsupported {
                                    at: field,
                                    what: "a stack displacement with no room to be rebased",
                                })?;
                            out[start + field..start + field + 4]
                                .copy_from_slice(&new.to_le_bytes());
                        }
                        _ => {
                            return Err(PrologueError::Unsupported {
                                at: field,
                                what: "a stack displacement of an odd size",
                            });
                        }
                    }
                }
                Step::Jmp { aimed } => match i32::try_from(aimed as i64 - (ip as i64 + 5)) {
                    Ok(rel) => {
                        out.push(0xE9);
                        out.extend_from_slice(&rel.to_le_bytes());
                    }
                    Err(_) => out.extend_from_slice(&absolute_jump(aimed)),
                },
                Step::Jcc { cc, aimed } => {
                    if let Ok(rel) = i32::try_from(aimed as i64 - (ip as i64 + 6)) {
                        out.extend_from_slice(&[0x0F, 0x80 | (cc & 15)]);
                        out.extend_from_slice(&rel.to_le_bytes());
                    } else {
                        // The other condition over an absolute jump: j!cc
                        // +14; jmp [rip+0]; dq aimed.
                        out.extend_from_slice(&[0x70 | ((cc ^ 1) & 15), 14]);
                        out.extend_from_slice(&absolute_jump(aimed));
                    }
                }
                Step::Call { aimed } => match i32::try_from(aimed as i64 - (ip as i64 + 5)) {
                    Ok(rel) => {
                        out.push(0xE8);
                        out.extend_from_slice(&rel.to_le_bytes());
                    }
                    Err(_) => {
                        // call [rip+2]; jmp +8; dq aimed.
                        out.extend_from_slice(&[0xFF, 0x15, 0x02, 0x00, 0x00, 0x00, 0xEB, 0x08]);
                        out.extend_from_slice(&(aimed as u64).to_le_bytes());
                    }
                },
            }
        }
        Ok(())
    }
}

/// `jmp [rip+0]`, followed by the address.
fn absolute_jump(to: usize) -> [u8; 14] {
    let mut jump = [0u8; 14];
    jump[..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    jump[6..].copy_from_slice(&(to as u64).to_le_bytes());
    jump
}

/// Whether an operand access reads, writes, or both.
fn reads(access: OpAccess) -> bool {
    matches!(access, OpAccess::Read | OpAccess::CondRead | OpAccess::ReadWrite | OpAccess::ReadCondWrite)
}

fn writes(access: OpAccess) -> bool {
    matches!(access, OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite)
}

/// The instruction's bytes without the prefixes a branch ignores, or `None`
/// if one of them changes what the branch means (66, 67).
fn strip_branch_prefixes(bytes: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        match b {
            0x66 | 0x67 => return None,
            0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0xF0 | 0xF2 | 0xF3 | 0x40..=0x4F => i += 1,
            _ => break,
        }
    }
    Some(&bytes[i..])
}

fn classify(
    ins: &Instruction,
    decoder: &Decoder<'_>,
    bytes: &[u8],
    at: usize,
    entry: Entry,
) -> Result<Step, PrologueError> {
    let refuse = |what: &'static str| Err(PrologueError::Unsupported { at, what });
    if ins.mnemonic() == Mnemonic::Hlt {
        return refuse("hlt");
    }
    // What an instruction does to rbp and rsp: a frame built from the stack
    // pointer, or restored from it, cannot be moved, for the rest of the
    // function (which is not moved) goes on using it.
    let (mut reads_rsp, mut writes_rsp, mut reads_rbp, mut writes_rbp) =
        (false, false, false, false);
    let mut factory = InstructionInfoFactory::new();
    let info = factory.info(ins);
    for i in 0..ins.op_count() {
        if ins.op_kind(i) != OpKind::Register {
            continue;
        }
        let (access, reg) = (info.op_access(i), ins.op_register(i));
        reads_rsp |= reg == Register::RSP && reads(access);
        writes_rsp |= reg == Register::RSP && writes(access);
        reads_rbp |= reg == Register::RBP && reads(access);
        writes_rbp |= reg == Register::RBP && writes(access);
    }
    if writes_rbp && reads_rsp {
        return refuse("sets rbp from rsp");
    }
    if writes_rsp && reads_rbp {
        return refuse("sets rsp from rbp");
    }
    if writes_rsp && ins.mnemonic() == Mnemonic::And {
        return refuse("aligns rsp");
    }
    if matches!(ins.mnemonic(), Mnemonic::Enter | Mnemonic::Leave) {
        return refuse("builds or restores a frame pointer");
    }
    if writes_rsp && ins.mnemonic() == Mnemonic::Pop {
        return refuse("restores rsp");
    }
    // Arithmetic on rsp itself keeps its meaning: the frame moves with it.
    if writes_rsp {
        return Ok(Step::Raw);
    }
    // A branch that is not direct cannot be moved: what it reads may be a
    // register or memory the copy changes.
    match ins.flow_control() {
        FlowControl::IndirectCall | FlowControl::IndirectBranch => {
            return refuse("an indirect branch");
        }
        FlowControl::Return => return refuse("a return"),
        _ => {}
    }
    match ins.memory_base() {
        Register::RBP => return refuse("an operand of the frame pointer"),
        Register::RSP if entry == Entry::Call => {
            let offsets = decoder.get_constant_offsets(ins);
            let (field, size) = (offsets.displacement_offset(), offsets.displacement_size());
            let value = match size {
                1 => i64::from(bytes[field] as i8),
                4 => i64::from(i32::from_le_bytes(
                    bytes[field..field + 4].try_into().expect("four bytes"),
                )),
                _ => return refuse("a stack operand with no displacement to rebase"),
            };
            let new = value + CALL_DEPTH;
            if (size == 1 && i8::try_from(new).is_err()) || (size == 4 && i32::try_from(new).is_err())
            {
                return refuse("a stack displacement with no room to be rebased");
            }
            return Ok(Step::Stack { field, size, value });
        }
        _ => {}
    }
    if ins.is_ip_rel_memory_operand() && ins.mnemonic() != Mnemonic::Nop {
        if ins.memory_base() != Register::RIP {
            return refuse("a relative operand that is not rip's");
        }
        let offsets = decoder.get_constant_offsets(ins);
        if offsets.displacement_size() != 4 {
            return refuse("a relative operand narrower than four bytes");
        }
        return Ok(Step::Rip {
            field: offsets.displacement_offset(),
            aimed: ins.ip_rel_memory_address() as usize,
        });
    }
    match ins.flow_control() {
        FlowControl::Next => Ok(Step::Raw),
        FlowControl::Call | FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch => {
            let Some(code) = strip_branch_prefixes(bytes) else {
                return refuse("a prefix that changes what the branch means");
            };
            let aimed = ins.near_branch_target() as usize;
            match (ins.flow_control(), code) {
                (FlowControl::Call, [0xE8, _, _, _, _]) => Ok(Step::Call { aimed }),
                (FlowControl::UnconditionalBranch, [0xEB, _] | [0xE9, _, _, _, _]) => {
                    Ok(Step::Jmp { aimed })
                }
                (FlowControl::ConditionalBranch, [cc @ 0x70..=0x7F, _]) => {
                    Ok(Step::Jcc { cc: cc & 15, aimed })
                }
                (FlowControl::ConditionalBranch, [0x0F, cc @ 0x80..=0x8F, _, _, _, _]) => {
                    Ok(Step::Jcc { cc: cc & 15, aimed })
                }
                _ => refuse("this branch"),
            }
        }
        FlowControl::IndirectCall | FlowControl::IndirectBranch => refuse("an indirect branch"),
        FlowControl::Return => refuse("a return"),
        _ => refuse("this instruction's control flow"),
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, Prologue, PrologueError};

    /// `mov [rsp+8], rbx; push rbp; sub rsp, 0x20; jmp +0x16` - the usual
    /// start of a function that spills rbx, keeps a frame and tail-jumps.
    const SPILL_FRAME: [u8; 15] = [
        0x48, 0x89, 0x5C, 0x24, 0x08, // mov [rsp+8], rbx
        0x55, // push rbp
        0x48, 0x83, 0xEC, 0x20, // sub rsp, 0x20
        0xE9, 0x16, 0x00, 0x00, 0x00, // jmp +0x16
    ];

    #[test]
    fn a_spill_and_frame_prologue_is_rebased_and_its_tail_jump_moved() {
        let target = 0x1000;
        let prologue =
            Prologue::decode(target, &SPILL_FRAME, SPILL_FRAME.len(), Entry::Call).unwrap();
        assert_eq!(prologue.len(), SPILL_FRAME.len());
        let mut copy = Vec::new();
        prologue.emit(target + 0x2000, &mut copy).unwrap();
        assert_eq!(
            copy,
            [
                0x48, 0x89, 0x5C, 0x24, 0x10, // mov [rsp+16], rbx: the call's return address is 8 below
                0x55, // push rbp
                0x48, 0x83, 0xEC, 0x20, // sub rsp, 0x20
                0xE9, 0x16, 0xE0, 0xFF, 0xFF, // jmp to the same place from 0x2000 further on
            ]
        );
    }

    #[test]
    fn a_prologue_reached_by_jump_is_copied_as_it_is() {
        let target = 0x1000;
        let prologue =
            Prologue::decode(target, &SPILL_FRAME, SPILL_FRAME.len(), Entry::Jump).unwrap();
        let mut copy = Vec::new();
        prologue.emit(target, &mut copy).unwrap();
        assert_eq!(copy, SPILL_FRAME);
    }

    #[test]
    fn a_rip_relative_operand_is_aimed_at_the_same_place() {
        let target = 0x1000;
        // mov rax, [rip+0x10]: aims at 0x1017.
        let bytes = [0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00];
        let prologue = Prologue::decode(target, &bytes, 5, Entry::Jump).unwrap();
        assert_eq!(prologue.reach(), 0x1000..0x101B);
        let mut copy = Vec::new();
        prologue.emit(0x2000, &mut copy).unwrap();
        assert_eq!(copy, [0x48, 0x8B, 0x05, 0x10, 0xF0, 0xFF, 0xFF]);
    }

    #[test]
    fn a_frame_pointer_is_refused() {
        // push rbp; mov rbp, rsp; sub rsp, 0x20
        let bytes = [0x55, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xEC, 0x20];
        for entry in [Entry::Jump, Entry::Call] {
            let refused = Prologue::decode(0x1000, &bytes, 5, entry);
            assert!(
                matches!(refused, Err(PrologueError::Unsupported { at: 1, .. })),
                "{entry:?}"
            );
        }
    }

    #[test]
    fn a_stack_operand_with_no_displacement_field_is_refused_when_called() {
        // mov rax, [rsp]
        let bytes = [0x48, 0x8B, 0x04, 0x24, 0x90];
        assert!(matches!(
            Prologue::decode(0x1000, &bytes, 5, Entry::Call),
            Err(PrologueError::Unsupported { at: 0, .. })
        ));
        assert!(Prologue::decode(0x1000, &bytes, 5, Entry::Jump).is_ok());
    }

    #[test]
    fn a_stack_displacement_that_cannot_grow_in_a_byte_is_refused() {
        // mov rax, [rsp+0x78]: 0x78 + 8 does not fit a signed byte.
        let bytes = [0x48, 0x8B, 0x44, 0x24, 0x78, 0x90];
        assert!(matches!(
            Prologue::decode(0x1000, &bytes, 5, Entry::Call),
            Err(PrologueError::Unsupported { at: 0, .. })
        ));
        assert!(Prologue::decode(0x1000, &bytes, 5, Entry::Jump).is_ok());
    }

    #[test]
    fn a_wide_stack_displacement_is_rebased() {
        // mov rax, [rsp+0x80]
        let bytes = [0x48, 0x8B, 0x84, 0x24, 0x80, 0x00, 0x00, 0x00];
        let prologue = Prologue::decode(0x1000, &bytes, 5, Entry::Call).unwrap();
        let mut copy = Vec::new();
        prologue.emit(0x2000, &mut copy).unwrap();
        assert_eq!(copy, [0x48, 0x8B, 0x84, 0x24, 0x88, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn a_short_conditional_jump_grows_to_a_long_one() {
        // je +0x10; nop; nop; nop
        let bytes = [0x74, 0x10, 0x90, 0x90, 0x90];
        let prologue = Prologue::decode(0x1000, &bytes, 5, Entry::Jump).unwrap();
        let mut copy = Vec::new();
        prologue.emit(0x2000, &mut copy).unwrap();
        assert_eq!(copy, [0x0F, 0x84, 0x0C, 0xF0, 0xFF, 0xFF, 0x90, 0x90, 0x90]);
    }

    #[test]
    fn an_indirect_branch_is_refused() {
        // call [rip+0x40]
        let call = [0xFF, 0x15, 0x40, 0x00, 0x00, 0x00];
        assert!(matches!(
            Prologue::decode(0x1000, &call, 5, Entry::Jump),
            Err(PrologueError::Unsupported { at: 0, .. })
        ));
        // jmp rax
        let jmp = [0xFF, 0xE0, 0x90, 0x90, 0x90];
        assert!(matches!(
            Prologue::decode(0x1000, &jmp, 5, Entry::Jump),
            Err(PrologueError::Unsupported { at: 0, .. })
        ));
    }

    #[test]
    fn a_return_is_refused() {
        let bytes = [0xC3, 0x90, 0x90, 0x90, 0x90];
        assert!(matches!(
            Prologue::decode(0x1000, &bytes, 5, Entry::Jump),
            Err(PrologueError::Unsupported { at: 0, .. })
        ));
    }

    #[test]
    fn a_branch_into_the_prologue_is_refused() {
        // mov [rsp+8], rbx; nop * 5; jmp -11 (to prologue+1)
        let bytes = [
            0x48, 0x89, 0x5C, 0x24, 0x08, 0x90, 0x90, 0x90, 0x90, 0x90, 0xEB, 0xF5,
        ];
        assert!(matches!(
            Prologue::decode(0x1000, &bytes, 5, Entry::Jump),
            Err(PrologueError::BranchInto(1))
        ));
    }

    #[test]
    fn the_minimum_length_and_the_limit_are_kept() {
        // 40 nops, asked for 40: past the prologue limit.
        let bytes = [0x90u8; 40];
        assert!(matches!(
            Prologue::decode(0x1000, &bytes, 40, Entry::Jump),
            Err(PrologueError::TooLong(_))
        ));
        // An invalid byte in 64-bit mode.
        let bytes = [0x06, 0x90, 0x90, 0x90, 0x90];
        assert!(matches!(
            Prologue::decode(0x1000, &bytes, 5, Entry::Jump),
            Err(PrologueError::Undecodable(0))
        ));
    }
}
