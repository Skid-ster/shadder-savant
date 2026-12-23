//! Random GFX10 programs, checked against a CPU reference.
//!
//! The generator is a seeded grammar over a small, exactly-specified VALU
//! vocabulary; every program ends by storing its eight live VGPRs through a
//! UAV. The CPU reference below is written from RDNA2 semantics, and the
//! emitted DXIL is run on WARP and on the card: a WARP-vs-reference mismatch
//! points at the lowering, a card-vs-WARP mismatch at the driver.
//!
//! The oracle is WARP, not a second interpreter of ours: LARP has no gfx10
//! interpreter (only the bitcode optimiser has a random-program interpreter,
//! `emit/bitcode/opt.rs:11808`). If no adapter is available the test still
//! checks the decode/IR/emit invariants and says so on stderr.

use std::mem::ManuallyDrop;

use larp_shader::dxbc::Container;
use larp_shader::gfx10;
use larp_shader::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use larp_shader::{emit, io, ir, resource, structure};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

const S_ENDPGM: u32 = 0xBF81_0000;

// ---- seeded RNG ------------------------------------------------------------

/// splitmix64: tiny, deterministic, and good enough for a grammar.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

// ---- instruction encoders (GFX10) -------------------------------------------

/// `s_mov_b32 sdst, src0`; `src0` 0xFF appends a literal.
fn s_mov_b32(sdst: u32, src0: u32, literal: Option<u32>) -> Vec<u32> {
    let mut w = vec![0xBE80_0000 | sdst << 16 | 0x03 << 8 | src0];
    if let Some(x) = literal {
        w.push(x);
    }
    w
}

/// `s_load_dwordx4 sdst, s[base:base+1], 0`.
fn s_load_dwordx4(sdst: u32, base: u32) -> [u32; 2] {
    const S_LOAD_DWORDX4: u32 = 0x002;
    [
        0x3D << 26 | S_LOAD_DWORDX4 << 18 | sdst << 6 | (base >> 1),
        125 << 25,
    ]
}

/// VOP1 `op vdst, src0`.
fn vop1(opcode: u32, vdst: u32, src0: u32) -> u32 {
    0x7E00_0000 | vdst << 17 | opcode << 9 | src0
}

/// VOP2 `op vdst, src0, v<src1>`; `src0` is the 9-bit code, `src1` a VGPR.
fn vop2(opcode: u32, vdst: u32, src0: u32, src1: u32) -> u32 {
    opcode << 25 | vdst << 17 | src1 << 9 | src0
}

/// VOP3 `op vdst, src0, src1` with two 9-bit source codes.
fn vop3_2(opcode: u32, vdst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [0x35 << 26 | opcode << 16 | vdst, src1 << 9 | src0]
}

/// `buffer_store_dword v[addr], vdata, s[base:base+3], off` at byte `offset`:
/// the data register is `w1` bits 8..15, the address `w1` bits 0..7 (0 here).
fn buffer_store_dword(vdata: u32, base: u32, offset: u32) -> [u32; 2] {
    const BUFFER_STORE_DWORD: u32 = 0x01c;
    [
        0x38 << 26 | BUFFER_STORE_DWORD << 18 | (offset & 0xFFF),
        0x80 << 24 | (base >> 2) << 16 | (vdata & 0xFF) << 8,
    ]
}

// ---- the generated program -------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Bin {
    AddNc,
    SubNc,
    And,
    Or,
    Xor,
    MinU,
    MaxU,
    LshlRev,
    LshrRev,
    AshrRev,
}

impl Bin {
    const ALL: [Bin; 10] = [
        Bin::AddNc,
        Bin::SubNc,
        Bin::And,
        Bin::Or,
        Bin::Xor,
        Bin::MinU,
        Bin::MaxU,
        Bin::LshlRev,
        Bin::LshrRev,
        Bin::AshrRev,
    ];

    fn opcode(self) -> u32 {
        match self {
            Bin::AddNc => 0x25,
            Bin::SubNc => 0x26,
            Bin::And => 0x1b,
            Bin::Or => 0x1c,
            Bin::Xor => 0x1d,
            Bin::MinU => 0x13,
            Bin::MaxU => 0x14,
            Bin::LshlRev => 0x1a,
            Bin::LshrRev => 0x16,
            Bin::AshrRev => 0x18,
        }
    }

    /// RDNA2 semantics, lane-wise: `dst = f(src0, src1)`.
    fn apply(self, a: u32, b: u32) -> u32 {
        match self {
            Bin::AddNc => a.wrapping_add(b),
            Bin::SubNc => a.wrapping_sub(b),
            Bin::And => a & b,
            Bin::Or => a | b,
            Bin::Xor => a ^ b,
            Bin::MinU => a.min(b),
            Bin::MaxU => a.max(b),
            // the "rev" forms: the value is src1, the shift amount src0.
            Bin::LshlRev => b.wrapping_shl(a & 31),
            Bin::LshrRev => b >> (a & 31),
            Bin::AshrRev => ((b as i32) >> (a & 31)) as u32,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Src {
    V(u32),
    Lit(u32),
}

impl Src {
    fn code(self) -> u32 {
        match self {
            Src::V(r) => 256 + r,
            Src::Lit(_) => 0xFF,
        }
    }

    fn literal(self) -> Option<u32> {
        match self {
            Src::Lit(x) => Some(x),
            Src::V(_) => None,
        }
    }

    fn value(self, v: &[u32; 8]) -> u32 {
        match self {
            Src::V(r) => v[r as usize],
            Src::Lit(x) => x,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Bin(Bin, u32, u32, u32),
    Not(u32, Src),
    MulLo(u32, u32, u32),
    Mov(u32, Src),
    /// An SGPR-side instruction whose result nothing reads: it exercises the
    /// decoder and the scalar path without changing the reference.
    Noise,
}

struct Program {
    words: Vec<u32>,
    steps: Vec<Step>,
}

impl Program {
    fn code(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// The CPU reference: eight VGPRs after the program's VALU steps.
    fn evaluate(&self, input: [u32; 4]) -> [u32; 8] {
        let mut v = [
            input[0], input[1], input[2], input[3], input[0], input[1], input[2], input[3],
        ];
        for step in &self.steps {
            match *step {
                Step::Bin(op, dst, a, b) => {
                    let r = op.apply(v[a as usize], v[b as usize]);
                    v[dst as usize] = r;
                }
                Step::Not(dst, a) => v[dst as usize] = !a.value(&v),
                Step::MulLo(dst, a, b) => v[dst as usize] = v[a as usize].wrapping_mul(v[b as usize]),
                Step::Mov(dst, a) => v[dst as usize] = a.value(&v),
                Step::Noise => {}
            }
        }
        v
    }
}

/// Builds one program. Deterministic in `seed`.
fn generate(seed: u64) -> Program {
    let mut rng = Rng::new(seed);
    let mut words = Vec::new();
    let mut steps = Vec::new();

    words.extend(s_mov_b32(5, 0x80, None)); // s5 = 0
    words.extend(s_load_dwordx4(8, 4)); // s[8:11] = the output UAV descriptor
    for r in 0..8u32 {
        words.push(vop1(0x01, r, r % 4)); // v[r] = s[r % 4]
    }

    let count = 6 + rng.below(13);
    for _ in 0..count {
        match rng.below(15) {
            0..=9 => {
                let op = Bin::ALL[rng.below(Bin::ALL.len() as u64) as usize];
                let (dst, a, b) = (rng.below(8) as u32, rng.below(8) as u32, rng.below(8) as u32);
                words.push(vop2(op.opcode(), dst, 256 + a, b));
                steps.push(Step::Bin(op, dst, a, b));
            }
            10 | 11 => {
                let dst = rng.below(8) as u32;
                let src = Src::V(rng.below(8) as u32);
                words.push(vop1(0x37, dst, src.code())); // v_not_b32
                steps.push(Step::Not(dst, src));
            }
            12 => {
                let (dst, a, b) = (rng.below(8) as u32, rng.below(8) as u32, rng.below(8) as u32);
                words.extend(vop3_2(0x169, dst, 256 + a, 256 + b)); // v_mul_lo_u32
                steps.push(Step::MulLo(dst, a, b));
            }
            13 => {
                let dst = rng.below(8) as u32;
                let src = if rng.below(3) == 0 {
                    Src::Lit(rng.next() as u32)
                } else {
                    Src::V(rng.below(8) as u32)
                };
                words.push(vop1(0x01, dst, src.code())); // v_mov_b32
                if let Some(x) = src.literal() {
                    words.push(x);
                }
                steps.push(Step::Mov(dst, src));
            }
            _ => {
                let sdst = 16 + rng.below(8) as u32;
                let x = rng.next() as u32;
                words.extend(s_mov_b32(sdst, 0xFF, Some(x)));
                steps.push(Step::Noise);
            }
        }
    }

    for r in 0..8u32 {
        words.extend(buffer_store_dword(r, 8, 4 * r));
    }
    words.push(S_ENDPGM);
    Program { words, steps }
}

// ---- the emit pipeline -----------------------------------------------------

fn native(program: &Program) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1,
            threads: [1, 1, 1],
        }),
        code: program.code(),
    }
}

fn lower(n: &NativeProgram) -> Result<emit::HostShader, String> {
    let p = ir::build(&n.code, n.wave64, n.vgprs).map_err(|e| format!("ir::build: {e}"))?;
    let st = structure::structure(&p).map_err(|e| format!("structure: {e}"))?;
    let res = resource::track(&p, &n.layout, n.stage, Some(&st))
        .map_err(|e| format!("resource::track: {e}"))?;
    let io = io::raise(&p, n).map_err(|e| format!("io::raise: {e}"))?;
    let c = Container::default();
    emit::emit(&c, n, &p, &st, &io, &res).map_err(|e| format!("emit: {e}"))
}

fn validate(shader: &emit::HostShader) -> Result<(), String> {
    let Ok(mut v) = emit::validator::Validator::load(emit::validator::Validator::default_path().as_deref())
    else {
        return Ok(());
    };
    let mut copy = shader.dxil.clone();
    v.validate(&mut copy)
}

// ---- the D3D12 runner (the conformance harness's, reused) ------------------

fn err(e: windows::core::Error) -> String {
    format!("{e}")
}

/// The hardware adapters (not software, with memory of their own), then WARP.
fn adapters() -> Vec<(Option<u32>, String)> {
    let mut out = Vec::new();
    // SAFETY: plain DXGI enumeration with valid out pointers.
    unsafe {
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0)) else {
            return out;
        };
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            if let Ok(d) = a.GetDesc1()
                && d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0
                && d.DedicatedVideoMemory > 0
            {
                let n = d.Description.iter().take_while(|&&c| c != 0).count();
                out.push((Some(i), String::from_utf16_lossy(&d.Description[..n])));
            }
            i += 1;
        }
        if let Ok(w) = factory.EnumWarpAdapter::<IDXGIAdapter1>()
            && w.GetDesc1().is_ok()
        {
            out.push((None, "WARP".into()));
        }
    }
    out
}

struct Gpu {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

impl Gpu {
    fn new(index: Option<u32>) -> Result<Gpu, String> {
        // SAFETY: plain D3D12/DXGI calls with valid out pointers.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(err)?;
            let adapter: IDXGIAdapter1 = match index {
                Some(i) => factory.EnumAdapters1(i).map_err(err)?,
                None => factory.EnumWarpAdapter().map_err(err)?,
            };
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).map_err(err)?;
            let device = device.ok_or("no device")?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    ..Default::default()
                })
                .map_err(err)?;
            Ok(Gpu { device, queue })
        }
    }

    /// Runs `dxil` once: `ud` is the root-constant buffer (`b0`), the output
    /// UAV is heap slot 0, and the table list and shift list are zeroed.
    fn run(&self, dxil: &[u8], ud: &[u32], out_dwords: usize) -> Result<Vec<u32>, String> {
        // SAFETY: D3D12 objects are created and used on this thread only, every
        // buffer outlives the command list that uses it, and the fence wait
        // finishes the GPU work before the read-back.
        unsafe {
            let d = &self.device;
            let range = D3D12_DESCRIPTOR_RANGE1 {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: u32::from(emit::SLOT_TABLES),
                RegisterSpace: emit::ROOT_CBV_SPACE,
                Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
                OffsetInDescriptorsFromTableStart: 0,
            };
            let params = [
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: emit::USER_DATA_SPACE,
                            Num32BitValues: ud.len() as u32,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: &range,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                            ShaderRegister: u32::from(emit::SLOT_SHIFTS),
                            RegisterSpace: emit::ROOT_CBV_SPACE,
                            Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
            ];
            let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
                Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                    Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                        NumParameters: params.len() as u32,
                        pParameters: params.as_ptr(),
                        Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
                        ..Default::default()
                    },
                },
            };
            let mut blob: Option<ID3DBlob> = None;
            D3D12SerializeVersionedRootSignature(&desc, &mut blob, None)
                .map_err(|e| format!("serialize root signature: {e}"))?;
            let blob = blob.ok_or("no root signature blob")?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let rs: ID3D12RootSignature = d.CreateRootSignature(0, bytes).map_err(err)?;
            let pso: ID3D12PipelineState = d
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: ManuallyDrop::new(Some(rs.clone())),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
                .map_err(|e| format!("pipeline: {e}"))?;

            let out_bytes = (out_dwords * 4).max(256) as u64;
            let out = buffer(d, out_bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, true)?;
            let readback = buffer(
                d,
                out_bytes,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_STATE_COPY_DEST,
                false,
            )?;
            let list_buf = buffer(
                d,
                256,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                false,
            )?;
            let shifts_buf = buffer(
                d,
                256,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                false,
            )?;
            for b in [&list_buf, &shifts_buf] {
                let mut p = std::ptr::null_mut();
                b.Map(0, None, Some(&mut p)).map_err(err)?;
                std::ptr::write_bytes(p.cast::<u8>(), 0, 256);
                b.Unmap(0, None);
            }
            let heap: ID3D12DescriptorHeap = d
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(err)?;
            let inc = d.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            let start = heap.GetCPUDescriptorHandleForHeapStart();
            d.CreateUnorderedAccessView(
                &out,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: (out_bytes / 4) as u32,
                            StructureByteStride: 0,
                            CounterOffsetInBytes: 0,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        },
                    },
                }),
                start,
            );
            let mut at = start;
            at.ptr += inc as usize;
            d.CreateShaderResourceView(
                &list_buf,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: 64,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                }),
                at,
            );

            let alloc: ID3D12CommandAllocator =
                d.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE).map_err(err)?;
            let list: ID3D12GraphicsCommandList = d
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &alloc, &pso)
                .map_err(err)?;
            list.ResourceBarrier(&[transition(
                &out,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(&rs);
            list.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
            let mut gpu_at = heap.GetGPUDescriptorHandleForHeapStart();
            gpu_at.ptr += u64::from(inc);
            list.SetComputeRootDescriptorTable(1, gpu_at);
            list.SetComputeRootShaderResourceView(2, shifts_buf.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);
            list.ResourceBarrier(&[transition(
                &out,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&readback, 0, &out, 0, (out_dwords * 4) as u64);
            list.Close().map_err(err)?;
            self.queue.ExecuteCommandLists(&[Some(list.cast().map_err(err)?)]);
            let fence: ID3D12Fence = d.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err)?;
            self.queue.Signal(&fence, 1).map_err(err)?;
            let ev: HANDLE = CreateEventW(None, false, false, None).map_err(err)?;
            fence.SetEventOnCompletion(1, ev).map_err(err)?;
            WaitForSingleObject(ev, INFINITE);
            let _ = CloseHandle(ev);
            let removed = d.GetDeviceRemovedReason();
            if removed.is_err() {
                return Err(format!("device removed: {removed:?}"));
            }
            let mut p = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut p)).map_err(err)?;
            let out = std::slice::from_raw_parts(p.cast::<u32>(), out_dwords).to_vec();
            readback.Unmap(0, None);
            Ok(out)
        }
    }
}

fn buffer(
    d: &ID3D12Device,
    size: u64,
    heap: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    uav: bool,
) -> Result<ID3D12Resource, String> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if uav {
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
        } else {
            D3D12_RESOURCE_FLAG_NONE
        },
        ..Default::default()
    };
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptors and out pointer.
    unsafe {
        d.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: heap,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut r,
        )
        .map_err(err)?;
    }
    r.ok_or_else(|| "buffer".into())
}

fn transition(
    r: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed COM pointer, not released by the barrier.
                pResource: unsafe { std::mem::transmute_copy(r) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

// ---- tests -----------------------------------------------------------------

/// Decode invariants that need no GPU: every word belongs to exactly one
/// known instruction, and the SSA lift and structurer accept the program.
fn check_shape(p: &Program) {
    let code = p.code();
    let decoded = gfx10::decode(&code).expect("the generated program decodes");
    let mut at = 0;
    for inst in &decoded {
        assert_eq!(inst.offset, at, "instructions are contiguous");
        assert!(inst.name().is_some(), "known opcode at {at}");
        at += 4 * inst.words.len();
    }
    assert_eq!(at, code.len(), "every word is covered");
    let ssa = ir::build(&code, false, 8).expect("the program lifts to SSA");
    structure::structure(&ssa).expect("the CFG structures");
}

fn check(seed: u64, gpus: &[(String, Gpu)]) {
    let p = generate(seed);
    check_shape(&p);
    let n = native(&p);
    let shader = lower(&n).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
    validate(&shader).unwrap_or_else(|e| panic!("seed {seed}: invalid DXIL: {e}"));
    let again = lower(&n).expect("a second lowering");
    assert_eq!(shader.dxil, again.dxil, "seed {seed}: lowering is deterministic");

    let input = [
        seed as u32 ^ 0x1234_5678,
        (seed >> 32) as u32 ^ 0x9E37_79B9,
        (seed as u32).wrapping_mul(0x85EB_CA6B),
        ((seed >> 16) as u32).rotate_left(13),
    ];
    let want = p.evaluate(input);
    let ud = [input[0], input[1], input[2], input[3]];
    for (name, gpu) in gpus {
        match gpu.run(&shader.dxil, &ud, 8) {
            Ok(got) => assert_eq!(
                got, want,
                "seed {seed} on {name}: words {:08x?}",
                p.words
            ),
            Err(e) => panic!("seed {seed} on {name}: {e}"),
        }
    }
}

#[test]
fn random_programs_match_the_reference() {
    let gpus: Vec<(String, Gpu)> = adapters()
        .into_iter()
        .filter_map(|(index, name)| Gpu::new(index).ok().map(|g| (name, g)))
        .collect();
    if gpus.is_empty() {
        eprintln!("no D3D12 adapter: only the decode/IR/emit invariants run");
    }
    for seed in 0..32u64 {
        check(seed, &gpus);
    }
}

/// The same over many seeds, for a soak run: `cargo test -p larp-shader --test
/// random_gfx10 -- --ignored --nocapture`.
#[test]
#[ignore = "soak"]
fn random_programs_soak() {
    let gpus: Vec<(String, Gpu)> = adapters()
        .into_iter()
        .filter_map(|(index, name)| Gpu::new(index).ok().map(|g| (name, g)))
        .collect();
    for seed in 0..2000u64 {
        check(seed, &gpus);
    }
}
