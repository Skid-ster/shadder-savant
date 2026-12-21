//! RDNA2 in, DXIL value out: emits a synthetic console program, runs the
//! emitted DXIL on the host, and compares every output dword against a CPU
//! reference written from RDNA2 semantics.
//!
//! The CPU reference is the ground truth; WARP is the D3D12 reference and the
//! discrete card is the driver under test. A case whose CPU and WARP answers
//! agree but whose card answer differs points at the driver; one where WARP
//! differs from the CPU reference points at the lowering (SHADDER).

use std::mem::ManuallyDrop;

use larp_shader::dxbc::Container;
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

// ---- instruction encoders (GFX10) -------------------------------------------

/// `s_mov_b32 sdst, src0`.
fn s_mov_b32(sdst: u32, src0: u32) -> u32 {
    0xBE80_0000 | sdst << 16 | 0x03 << 8 | src0
}

/// `s_load_dwordx4 sdst, s[base:base+1], 0`: loads the output UAV's descriptor
/// from title memory (the host puts the descriptor list's address in `base`).
fn s_load_dwordx4(sdst: u32, base: u32) -> [u32; 2] {
    const S_LOAD_DWORDX4: u32 = 0x002;
    [
        0x3D << 26 | S_LOAD_DWORDX4 << 18 | sdst << 6 | (base >> 1),
        125 << 25,
    ]
}

/// `v_mov_b32 vdst, src0` (VOP1).
fn v_mov(vdst: u32, src0: u32) -> u32 {
    0x7E00_0200 | vdst << 17 | src0
}

/// A VOP2 instruction: `op vdst, src0, v<src1>`. `src0` is the decoder's 9-bit
/// code (inline constants as they are, a VGPR as 256 + n); `src1` is an
/// 8-bit VGPR number.
fn vop2(opcode: u32, vdst: u32, src0: u32, src1: u32) -> u32 {
    opcode << 25 | vdst << 17 | src1 << 9 | src0
}

/// A VOP3 instruction with two sources: `op vdst, src0, src1`, operand codes
/// as in [`vop2`].
fn vop3_2(opcode: u32, vdst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [0x35 << 26 | opcode << 16 | vdst, src1 << 9 | src0]
}

/// `buffer_store_dword vaddr, off, s[base:base+3], 0` (MUBUF, offset 0).
fn buffer_store_dword(vaddr: u32, base: u32) -> [u32; 2] {
    const BUFFER_STORE_DWORD: u32 = 0x01c;
    [
        0x38 << 26 | BUFFER_STORE_DWORD << 18 | vaddr,
        0x80 << 24 | (base >> 2) << 16,
    ]
}

// ---- the program -----------------------------------------------------------

/// The `scalar_scc` program shape: root constants `s0..s3` (the case's input
/// dwords) and one UAV table entry at `s4`, whose descriptor the code loads
/// into `s[8:11]` and stores through.
fn program(probe: &[u32], vgprs: u16) -> NativeProgram {
    let mut words = vec![s_mov_b32(5, 0x80)]; // s5 = 0
    words.extend(s_load_dwordx4(8, 4)); // s[8:11] = the output UAV descriptor
    words.extend_from_slice(probe);
    words.extend(buffer_store_dword(0, 8));
    words.push(S_ENDPGM);
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs,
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
            rsrc2: 5 << 1, // five user SGPRs: four root-constant dwords + the table entry
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// The emit pipeline of `scalar_scc.rs:85-97`: no translator change.
fn emit(native: &NativeProgram) -> Result<emit::HostShader, String> {
    let p = ir::build(&native.code, native.wave64, native.vgprs).map_err(|e| format!("ir::build: {e}"))?;
    let st = structure::structure(&p).map_err(|e| format!("structure: {e}"))?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))
        .map_err(|e| format!("resource::track: {e}"))?;
    let io = io::raise(&p, native).map_err(|e| format!("io::raise: {e}"))?;
    let c = Container {
        digest: [0; 16],
        version: (0, 0),
        size: 0,
        parts: Vec::new(),
        raw: &[],
    };
    emit::emit(&c, native, &p, &st, &io, &res).map_err(|e| format!("emit: {e}"))
}

fn validate(shader: &emit::HostShader) -> Result<(), String> {
    let Ok(mut v) = emit::validator::Validator::load(emit::validator::Validator::default_path().as_deref())
    else {
        return Ok(());
    };
    let mut copy = shader.dxil.clone();
    v.validate(&mut copy)
}

// ---- CPU references (RDNA2 semantics, never SHADDER's output) ---------------

fn join(lo: u32, hi: u32) -> i64 {
    (((hi as u64) << 32) | u64::from(lo)) as i64
}

/// `v_cmp_lt_i64` of `a = v[0:1]` and `b = v[1:2]`: dword 1 is shared.
fn i64_lt_shared(x: [u32; 3]) -> u32 {
    u32::from(join(x[0], x[1]) < join(x[1], x[2]))
}

/// The same compare if the lowering swapped the dwords of each operand.
fn i64_lt_swapped(x: [u32; 3]) -> u32 {
    u32::from(join(x[1], x[0]) < join(x[2], x[1]))
}

// ---- probes ----------------------------------------------------------------

/// `v_cmp_lt_i64 vcc, v[0:1], v[1:2]; v_cndmask_b32 v0, 0, 1, vcc`.
fn probe_i64_lt() -> Vec<u32> {
    const V_CMP_LT_I64: u32 = 0x0a1;
    const V_CNDMASK_B32: u32 = 0x001;
    const VCC: u32 = 106;
    let mut w = vec![v_mov(0, 0), v_mov(1, 1), v_mov(2, 2)];
    w.extend(vop3_2(V_CMP_LT_I64, VCC, 256, 257)); // v[0:1], v[1:2]
    w.push(v_mov(1, 129)); // v1 = 1
    w.push(vop2(V_CNDMASK_B32, 0, 128, 1)); // v0 = vcc ? v1 : 0
    w
}

/// `v_add_f32 v0, s0, v0` after `v0 = s1`: the canary that the dispatch and
/// readback path itself is sound.
fn probe_add_canary() -> Vec<u32> {
    const V_ADD_F32: u32 = 0x003;
    vec![v_mov(1, 1), vop2(V_ADD_F32, 0, 0, 1)]
}

/// `v_mul_f32 v0, s0, v1` after `v1 = s1`: `-0 * 1` must keep the sign.
fn probe_mul_negzero() -> Vec<u32> {
    const V_MUL_F32: u32 = 0x008;
    vec![v_mov(1, 1), vop2(V_MUL_F32, 0, 0, 1)]
}

/// `f32` multiply over the bit patterns, as IEEE 754 (NaN payload not
/// modelled; the probe's inputs are finite).
fn mul_bits(a: u32, b: u32) -> u32 {
    (f32::from_bits(a) * f32::from_bits(b)).to_bits()
}

// ---- the D3D12 runner (vendored from rdna2-conformance's gpu.rs) ------------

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
            // Root signature: b0 (user data), t252 table, t253 root SRV, and a
            // directly indexed CBV/SRV/UAV heap (the shape `larp-gpu` builds).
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
            // Slot 0: the output UAV, the view the shader's table entry names.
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
            // Slot 1: the table list (`t252`), all zeros: byte 0 names heap slot 0.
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

/// Runs `native` on every adapter and returns `(adapter, output)` per adapter.
fn run_all(native: &NativeProgram, ud: &[u32], out_dwords: usize) -> Vec<(String, Result<Vec<u32>, String>)> {
    let shader = emit(native).expect("program emits");
    validate(&shader).expect("DXIL validates");
    adapters()
        .into_iter()
        .map(|(index, name)| {
            let r = Gpu::new(index).and_then(|g| g.run(&shader.dxil, ud, out_dwords));
            (name, r)
        })
        .collect()
}

// ---- tests -----------------------------------------------------------------

/// Runs one case on every adapter and asserts each output against `want`,
/// after reporting all of them (a hardware failure must not hide WARP's
/// answer: the two together say whose bug it is).
fn check(native: &NativeProgram, ud: &[u32], out_dwords: usize, want: &[u32]) {
    let mut wrong = Vec::new();
    for (adapter, got) in run_all(native, ud, out_dwords) {
        match got {
            Ok(v) if v == want => println!("{adapter}: ok {v:?}"),
            Ok(v) => {
                println!("{adapter}: got {v:?}, want {want:?}");
                wrong.push(adapter);
            }
            Err(e) => {
                println!("{adapter}: {e}");
                wrong.push(adapter);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong on {wrong:?}");
}

#[test]
fn canary_dispatches() {
    // 1.0f + 2.0f = 3.0f
    let ud = [0x3F80_0000, 0x4000_0000, 0, 0, 0, 0, 0, 0];
    check(&program(&probe_add_canary(), 1), &ud, 1, &[0x4040_0000]);
}

/// The first red test: a `v_cmp_lt_i64` whose operands share a dword.
///
/// `a = i64::MIN` (`0x8000_0000_0000_0000`), `b = +2^31`
/// (`0x0000_0000_8000_0000`), so `a < b` is `1`. A lowering that swaps the
/// dwords of either operand answers `0`.
#[test]
fn i64_compare_shared_dword() {
    let input = [0x0000_0000, 0x8000_0000, 0x0000_0000];
    assert_eq!(i64_lt_shared(input), 1);
    assert_eq!(i64_lt_swapped(input), 0);
    let ud = [input[0], input[1], input[2], 0, 0, 0, 0, 0];
    check(&program(&probe_i64_lt(), 3), &ud, 1, &[1]);
}

/// A product that is `-0` must keep the sign (the proposal's `mul-negzero`).
/// FAST_FP may deliberately drop it (`nsz`): then this is a policy result, not
/// automatically a bug.
#[test]
fn mul_negative_zero_keeps_sign() {
    let input = [0x8000_0000, 0x3F80_0000]; // -0.0 * 1.0
    let ud = [input[0], input[1], 0, 0, 0, 0, 0, 0];
    check(&program(&probe_mul_negzero(), 2), &ud, 1, &[mul_bits(input[0], input[1])]);
}
