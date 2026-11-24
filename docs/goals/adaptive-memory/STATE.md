# Adaptive Global Memory Management

Baseline `bed43bba` on `goal/engine-foundation` incorporates the current engine policy and the accepted lighting work. The goal remains active until the ordinary game and editor pass the same constrained and recovering workloads.

## Runtime ownership

The game and editor use the same `memory` resource and the same texture and mesh streaming systems. Each admitted resource has one byte reservation. The streaming owner keeps it through reading, upload, publication, and allocation reuse. Known discarded reads release their reservation. An uploaded resource remains charged until the render asset and its allocator references are gone and the queue confirms work completion. The RAM and GPU probes run off the frame thread with at most one sample outstanding.

On Vulkan, the selected adapter's primary device-local heap supplies `VK_EXT_memory_budget` usage and budget. On DX12, the selected adapter's DXGI local segment supplies both values. The process usage includes other resources on that heap, such as terrain slabs, shadows, and render targets. The coordinator adjusts the current confirmed streaming baseline by the available headroom or deficit from that sample. Pending reservations still consume the resulting allowance. The full process usage is never added to stream reservations. Unified adapters also limit growth against available host RAM. On backends without a supported budget query, the configurable fallback applies.

`memory.fallback_streaming_bytes` defaults to 512 MiB and `memory.streaming_limit_bytes` optionally imposes a smaller shared limit. The initial GPU and host headroom defaults are 128 MiB and 512 MiB respectively. `memory.sample_ms` defaults to 1,000. Read byte limits and work scheduling remain separate. In the shared path, the old local mesh and texture capacity settings no longer block allocations. Mesh and texture still own their GPU objects and local allocators.

Shrinking the shared allowance stops new admissions while existing reservations exceed it. Reclamation first uses ordinary texture standby, idle shadow tails, and retained mesh data, with resident coarse geometry available during detail fallback. Retirement already scheduled counts toward reclaim progress, and its capacity returns only after the queue completion callback. Active texture quality degradation, prioritization when both streams need initial coverage, and separate host staging admissions remain open.

## C2 layer limit

The previously measured C2 restore used `c2_resident_layers = 256` and `atlas_bytes = 18,386,944`, exactly 256 layers of 71,824 bytes. Restore takes the minimum of configured working-layer count, affordable atlas layers after staging and receiver buffers, the created device's `max_texture_array_layers`, and occupied tiles. Bevy requests the adapter's limits in its functionality mode. Other modes can request smaller limits, so the adapter and created-device numbers must be reported separately. The historical setting therefore imposed a limit independently of the adapter. The source records, read/upload grants and shadow layout still need their own validation. This change does not alter the C2 layout.

## Acceptance in progress

- The release check of `mundus-viewer --features dlaa` passed. The focused optimized ledger test exercised 32 reductions and recoveries, including shared borrowing, failed admissions, and release after the modeled fence. Those results do not measure driver memory or native reclamation.
- Verify the ordinary Coastal game and editor join the same pool and report the adapter, device limits, and available budget.
- Add controlled reductions and recovery while both streaming owners have live work. Count reservations, actual retirement, pending upload and reconstruction against matched captures. Keep correctness coverage for active texture downgrades and coarse fallbacks.
- Add accounting for host payloads and GPU staging, distinguish logical leases from allocator backing capacity and bytes retained by other consumers, and measure scheduling overhead at representative scale.
- Make resource classes explicit enough for terrain, shadow and reflection owners to adopt the same admission and reclamation policy without replacing their allocators. Verify normal and fallback behavior on multiple constrained budgets.

Platform contracts are specified by the [Vulkan memory chapter](https://docs.vulkan.org/spec/latest/chapters/memory.html) and [DirectX resource heap specification](https://microsoft.github.io/DirectX-Specs/d3d/ResourceHeaps.html).
