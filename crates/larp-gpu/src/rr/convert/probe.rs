//! Sparse guide diagnostics. One pair of buffers belongs to one sampled
//! dispatch. The normal command-list lifetime handles completion, with no
//! fence waits or CPU reads from buffers the GPU might still be writing.

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{BUFFER_REST, SRVS, Views, buffer};
use crate::host::{HostList, transition};

const WORDS: usize = 25;
const BYTES: u64 = (WORDS * std::mem::size_of::<u32>()) as u64;

pub(super) struct Probe {
    frame: u64,
    counters: ID3D12Resource,
    readback: ID3D12Resource,
}

/// The descriptor must be initialized even on unsampled dispatches.
/// The caller sets the shader's probe flag only when this returns Some.
pub(super) fn bind(device: &ID3D12Device, views: &Views, frame: u64, enabled: bool) -> Option<Probe> {
    let probe = if enabled {
        Probe::new(device, frame)
            .inspect_err(|why| tracing::warn!(frame, "Ray Reconstruction: skipping GPU guide probe ({why})"))
            .ok()
    } else {
        None
    };
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: 0,
                NumElements: WORDS as u32,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            },
        },
    };
    // SAFETY: u6 is the last slot in this dispatch's heap. A null raw
    // buffer UAV has the same layout as a probe's counters.
    let resource = probe.as_ref().map(|p| &p.counters);
    unsafe { device.CreateUnorderedAccessView(resource, None, Some(&desc), views.at(SRVS + 6)) };
    probe
}

impl Probe {
    fn new(device: &ID3D12Device, frame: u64) -> Result<Self, String> {
        // A fresh committed default heap starts zeroed. The readback heap
        // stays in COPY_DEST for its entire lifetime.
        let counters = buffer(device, BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, "RR probe counters")?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: BYTES,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: the descriptor and output pointer live through creation.
        unsafe {
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made)
        }
        .map_err(|e| e.to_string())?;
        let readback = made.ok_or("no readback resource")?;
        crate::hostmem::committed(crate::hostmem::Pool::RayReconstruction, &heap, &readback);
        Ok(Self { frame, counters, readback })
    }

    pub(super) fn before(&self, list: &HostList) {
        // SAFETY: first use of this fresh buffer on the open guide list.
        unsafe {
            list.list.ResourceBarrier(&[transition(&self.counters, BUFFER_REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
        }
    }

    pub(super) fn after(self, list: &HostList) {
        // SAFETY: the transition orders shader writes before the copy.
        // Each buffer covers BYTES and both are held through completion.
        unsafe {
            list.list.ResourceBarrier(&[transition(
                &self.counters,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(&self.readback, 0, &self.counters, 0, BYTES);
            list.list.ResourceBarrier(&[transition(&self.counters, D3D12_RESOURCE_STATE_COPY_SOURCE, BUFFER_REST)]);
        }
        list.hold(Box::new(Completed(self)));
    }
}

/// Only probes handed to the list after recording the copy are read back.
struct Completed(Probe);

impl Drop for Completed {
    fn drop(&mut self) {
        let Probe { frame, readback, .. } = &self.0;
        let mut data = std::ptr::null_mut();
        // SAFETY: HostList releases its holds after GPU use. Read the
        // dedicated buffer once, copying every word before unmapping.
        let n = unsafe {
            if let Err(e) = readback.Map(0, None, Some(&mut data)) {
                tracing::warn!(frame = *frame, "Ray Reconstruction: probe readback unavailable ({e})");
                return;
            }
            let words = if data.is_null() { None } else { Some(data.cast::<[u32; WORDS]>().read_unaligned()) };
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            words
        };
        let Some(n) = n else { return };
        // An abandoned command list can release its holds without running.
        if n[0] == 0 {
            return;
        }
        tracing::info!(
            frame = *frame,
            samples = n[0], sky = n[1], no_hit_bound = n[2],
            ticket_ok = n[3], ticket_failed = n[4],
            phase_applied = n[5], phase_unavailable = n[6], surface_rejected = n[7],
            direct_hit = n[8], direct_miss = n[9], spatial = n[10], history = n[11], filled = n[24],
            unresolved = n[12],
            jitter_normal = n[13], jitter_opposite = n[14], jitter_none = n[15],
            distance_samples = n[16], minus_one = n[17], plus_one = n[18], other_negative = n[19],
            sequence_match = n[20], sequence_unavailable = n[21],
            owner_tested = n[22], owner_rejected = n[23],
            "Ray Reconstruction: GPU guide samples"
        );
    }
}
