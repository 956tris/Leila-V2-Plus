//! Live system-memory allocations we explicitly give to D3D12. The opening
//! cutscene measured roughly 9 GiB of shared GPU memory and 10 GiB of host
//! write-combined memory. Those totals cannot say whether the bytes are
//! windows, CPU mirrors, or staging, and a single buffer may be held by
//! both a list and a descriptor long after its original owner lets go.
//!
//! With `VICTORY_SHARED_MEMORY_STATS=1`, a D3D12 object's private-data
//! interface owns a charge. D3D12 releases it when destroying the object.
//! A buffer taken from a pool can replace the charge with its new purpose
//! without carrying accounting through every COM clone. Imported heaps
//! are counted once per heap, never once per placed view. Their backing
//! is the title's, and multiple imports can name the same physical pages.
//!
//! The total covers explicit system-memory allocation sizes, rather than
//! the GPU driver's residency decisions. Upload and readback suballocations
//! are covered by the backing buffer. Descriptor sizes are estimated from
//! handle increments and reported separately because the device chooses
//! the physical backing. Process-heap snapshots and DEFAULT-heap hash
//! buffers also have separate counters and are outside the shared total.
//!
//! In Step 1's cutscene a sample matched within 0.4 s measured 7,467 MiB
//! in Task Manager, 7,145 MiB in DXGI's non-local segment and 5,305 MiB
//! explicitly charged here. Driver allocations behind command objects and
//! PSOs have no byte sizes in our object descriptors. Count their live
//! objects and creations, and compare the residual (DXGI minus explicit
//! bytes) with allocator trimming off and on. Trim also releases some
//! list and scratch storage, so that difference measures the effect of
//! the policy. Timestamp payload and swap buffers are sized separately.

use std::ffi::c_void;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, ID3D12DescriptorHeap, ID3D12Device, ID3D12Heap,
    D3D12_COMMAND_LIST_TYPE, D3D12_QUERY_HEAP_DESC, D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
    ID3D12CommandAllocator, ID3D12GraphicsCommandList, ID3D12Object, ID3D12PipelineState,
    ID3D12QueryHeap, ID3D12Resource,
};
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Windows,
    TitleBuffers,
    CardCpu,
    TextureStaging,
    ListUploads,
    ListScratch,
    Readback,
    Send,
    Compare,
    DescriptorData,
    Indirect,
    Spare,
    Other,
    Imported,
    DescriptorVisible,
    DescriptorCpu,
    SnapshotCpu,
    HashLocal,
    QueryPayload,
    SwapBuffers,
}

const LABELS: [&str; Purpose::SwapBuffers as usize + 1] = [
    "windows", "title_buffers", "card_cpu", "texture_staging", "list_uploads", "list_scratch",
    "readback", "send", "compare", "descriptor_data", "indirect", "spare", "other", "imported",
    "descriptor_visible_est", "descriptor_cpu_est", "snapshots_cpu", "hashes_local",
    "timestamp_payload_est", "swap_back_buffers_est",
];
static LIVE: [AtomicU64; LABELS.len()] = [const { AtomicU64::new(0) }; LABELS.len()];

pub(crate) fn on() -> bool {
    // A mid-run start would miss allocations that already exist.
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::asked_for!("VICTORY_SHARED_MEMORY_STATS"))
}

pub(crate) struct Charge {
    counter: &'static AtomicU64,
    bytes: u64,
}

impl Charge {
    pub(crate) fn new(purpose: Purpose, bytes: u64) -> Option<Self> {
        on().then(|| Self::add(&LIVE[purpose as usize], bytes))
    }

    fn add(counter: &'static AtomicU64, bytes: u64) -> Self {
        counter.fetch_add(bytes, Ordering::Relaxed);
        Self { counter, bytes }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[repr(C)]
struct Notice {
    vtable: &'static IUnknown_Vtbl,
    refs: AtomicU32,
    _charge: Charge,
}

static NOTICE: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: query,
    AddRef: add_ref,
    Release: release,
};

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return HRESULT(0x8000_4003_u32 as i32);
    }
    // SAFETY: COM passed a writable out pointer and an interface ID.
    unsafe {
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: COM is calling through a reference to our Notice.
    unsafe { (*this.cast::<Notice>()).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: COM is releasing a reference to our Notice. The last one
    // owns the allocation and the charge.
    unsafe {
        let left = (*this.cast::<Notice>()).refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(this.cast::<Notice>()));
        }
        left
    }
}

fn attach(object: &ID3D12Object, charge: Charge) {
    const KEY: GUID = GUID::from_u128(0xb509f58a_614b_4885_9270_135ffabcab7b);
    let notice = Box::into_raw(Box::new(Notice { vtable: &NOTICE, refs: AtomicU32::new(1), _charge: charge }));
    // SAFETY: our Notice implements IUnknown and owns an initial reference.
    // The object keeps its own reference on success and releases any old tag.
    let result = unsafe { object.SetPrivateDataInterface(&KEY, &IUnknown::from_raw(notice.cast())) };
    if let Err(error) = result {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| tracing::warn!(%error, "could not account for a D3D12 allocation"));
    }
}

impl Purpose {
    pub(crate) fn buffer(self, resource: &ID3D12Resource, bytes: u64) {
        let bytes = bytes.max(1).next_multiple_of(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT.into());
        if let Some(charge) = Charge::new(self, bytes) {
            attach(resource, charge);
        }
    }
}

pub(crate) fn imported(heap: &ID3D12Heap) {
    if on() {
        // SAFETY: a plain query of a live heap.
        let bytes = unsafe { heap.GetDesc() }.SizeInBytes;
        if let Some(charge) = Charge::new(Purpose::Imported, bytes) {
            attach(heap, charge);
        }
    }
}

pub(crate) fn descriptor_heap(
    device: &ID3D12Device,
    desc: &D3D12_DESCRIPTOR_HEAP_DESC,
) -> windows::core::Result<ID3D12DescriptorHeap> {
    // SAFETY: plain creation; the descriptor is checked by D3D12.
    let heap: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(desc)? };
    if on() {
        let purpose = if desc.Flags.contains(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE) {
            Purpose::DescriptorVisible
        } else {
            Purpose::DescriptorCpu
        };
        // SAFETY: a plain query of the live device, for the kind just created.
        let step = unsafe { device.GetDescriptorHandleIncrementSize(desc.Type) };
        if let Some(charge) = Charge::new(purpose, u64::from(step) * u64::from(desc.NumDescriptors)) {
            attach(&heap, charge);
        }
    }
    Ok(heap)
}

/// Driver-managed allocations with no byte count in the D3D12 creation call.
#[derive(Clone, Copy)]
enum ObjectKind {
    Allocator,
    List,
    Pipeline,
}

const OBJECT_KINDS: usize = ObjectKind::Pipeline as usize + 1;
static OBJECTS: [AtomicU64; OBJECT_KINDS] = [const { AtomicU64::new(0) }; OBJECT_KINDS];
static OBJECTS_MADE: [AtomicU64; OBJECT_KINDS] = [const { AtomicU64::new(0) }; OBJECT_KINDS];

fn object(kind: ObjectKind, object: &ID3D12Object) {
    if on() {
        let kind = kind as usize;
        OBJECTS_MADE[kind].fetch_add(1, Ordering::Relaxed);
        attach(object, Charge::add(&OBJECTS[kind], 1));
    }
}

pub(crate) fn pipeline(pso: &ID3D12PipelineState) {
    object(ObjectKind::Pipeline, pso);
}

pub(crate) fn commands() -> [u64; 4] {
    let [allocators, lists] = [ObjectKind::Allocator, ObjectKind::List].map(|kind| kind as usize);
    [OBJECTS[allocators].load(Ordering::Relaxed), OBJECTS[lists].load(Ordering::Relaxed),
        OBJECTS_MADE[allocators].load(Ordering::Relaxed), OBJECTS_MADE[lists].load(Ordering::Relaxed)]
}

/// # Safety
/// The caller upholds D3D12's allocator creation contract.
pub(crate) unsafe fn command_allocator(
    device: &ID3D12Device, kind: D3D12_COMMAND_LIST_TYPE,
) -> windows::core::Result<ID3D12CommandAllocator> {
    // SAFETY: the caller supplies the live device and allocator type.
    let allocator: ID3D12CommandAllocator = unsafe { device.CreateCommandAllocator(kind)? };
    object(ObjectKind::Allocator, &allocator);
    Ok(allocator)
}

/// # Safety
/// The caller upholds D3D12's command-list creation contract.
pub(crate) unsafe fn command_list(
    device: &ID3D12Device, node: u32, kind: D3D12_COMMAND_LIST_TYPE,
    allocator: &ID3D12CommandAllocator, initial: Option<&ID3D12PipelineState>,
) -> windows::core::Result<ID3D12GraphicsCommandList> {
    // SAFETY: life and compatibility of the allocator and state are the caller's.
    let list: ID3D12GraphicsCommandList = unsafe { device.CreateCommandList(node, kind, allocator, initial)? };
    object(ObjectKind::List, &list);
    Ok(list)
}

/// # Safety
/// The caller upholds D3D12's query-heap creation contract.
pub(crate) unsafe fn query_heap(
    device: &ID3D12Device, desc: &D3D12_QUERY_HEAP_DESC, heap: &mut Option<ID3D12QueryHeap>,
) -> windows::core::Result<()> {
    // SAFETY: the caller supplies the device, descriptor and output.
    unsafe { device.CreateQueryHeap(desc, heap)? };
    if desc.Type == D3D12_QUERY_HEAP_TYPE_TIMESTAMP
        && let Some(heap) = heap
        && let Some(charge) = Charge::new(Purpose::QueryPayload, u64::from(desc.Count) * 8)
    {
        attach(heap, charge);
    }
    Ok(())
}

pub(crate) fn swap_buffers(
    device: &ID3D12Device, swap_chain: &windows::Win32::Graphics::Dxgi::IDXGISwapChain3, count: u32,
) {
    if !on() {
        return;
    }
    for index in 0..count {
        // SAFETY: plain queries of the existing DXGI buffers and their descriptors.
        let sized = unsafe {
            swap_chain.GetBuffer::<ID3D12Resource>(index).ok().map(|buffer| {
                let info = device.GetResourceAllocationInfo(0, &[buffer.GetDesc()]);
                (buffer, info.SizeInBytes)
            })
        };
        if let Some((buffer, bytes)) = sized
            && bytes != u64::MAX
            && let Some(charge) = Charge::new(Purpose::SwapBuffers, bytes)
        {
            attach(&buffer, charge);
        }
    }
}

const MIB: f64 = (1 << 20) as f64;

fn sample() -> [u64; LABELS.len()] {
    LIVE.each_ref().map(|bytes| bytes.load(Ordering::Relaxed))
}

fn shared(bytes: &[u64; LABELS.len()]) -> u64 {
    bytes[..Purpose::Imported as usize].iter().sum()
}

pub(crate) fn shared_mb() -> Option<f64> {
    on().then(|| shared(&sample()) as f64 / MIB)
}

pub(crate) fn log() {
    if !on() {
        return;
    }
    let mut bytes = sample();
    bytes[Purpose::SnapshotCpu as usize] += crate::shadow::snapshot_backing()[1];
    let private_mirror = crate::shadow::PRIVATE_CPU_BYTES.load(Ordering::Relaxed) as f64 / MIB;
    let mut line = format!("total={:.2}", shared(&bytes) as f64 / MIB);
    for (&label, bytes) in LABELS.iter().zip(bytes) {
        let _ = write!(line, " {label}={:.2}", bytes as f64 / MIB);
    }
    let dxgi = crate::host::host().and_then(|host| host.video_memory_groups()).map(|groups| groups[1][1] as f64 / MIB);
    let [allocators, lists, allocators_made, lists_made] = commands();
    let pipelines = OBJECTS[ObjectKind::Pipeline as usize].load(Ordering::Relaxed);
    let [trimmed_list, trimmed_prelude] = crate::host::ALLOCATOR_TRIMS.each_ref().map(|n| n.load(Ordering::Relaxed));
    // How much of the windows is ever read: their pages ever copied from
    // title memory, the windows a slot or a list still holds, and those made
    // for asks without a length (root views, on the 4 MiB grid).
    let w = crate::shadow::window_use();
    tracing::info!(
        dxgi_nonlocal_mib = ?dxgi,
        "shared GPU memory by purpose (MiB): {line} card_cpu_private={private_mirror:.2} \
         allocators_live={allocators} command_lists_live={lists} allocators_created={allocators_made} \
         command_lists_created={lists_made} title_psos_live={pipelines} \
         list_allocator_trims={trimmed_list} prelude_allocator_trims={trimmed_prelude} \
         windows_pages_copied={:.2} windows_slot_held={}/{:.2} windows_list_held={}/{:.2} \
         windows_unsized={}/{:.2} window_grid_kib={} {}",
        w[0] as f64 / MIB,
        w[1],
        w[2] as f64 / MIB,
        w[3],
        w[4] as f64 / MIB,
        w[5],
        w[6] as f64 / MIB,
        w[7] >> 10,
        crate::shadow::conflict_line(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_memory_tag_survives_clones_and_replaces_the_pool_charge() {
        let _turn = crate::indirect::tests::warp_turn();
        let device = crate::inplace::tests::warp().expect("WARP device");
        let heap = descriptor_heap(&device, &D3D12_DESCRIPTOR_HEAP_DESC {
            Type: windows::Win32::Graphics::Direct3D12::D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            ..Default::default()
        }).expect("descriptor heap");
        let (first, second) = (heap.clone(), heap.clone());
        static SPARE: AtomicU64 = AtomicU64::new(0);
        static ACTIVE: AtomicU64 = AtomicU64::new(0);
        attach(&heap, Charge::add(&SPARE, 1024));
        drop(heap);
        assert_eq!(SPARE.load(Ordering::Relaxed), 1024);
        attach(&first, Charge::add(&ACTIVE, 1024));
        assert_eq!(SPARE.load(Ordering::Relaxed), 0);
        drop(first);
        assert_eq!(ACTIVE.load(Ordering::Relaxed), 1024);
        drop(second);
        assert_eq!(ACTIVE.load(Ordering::Relaxed), 0);
    }
}
