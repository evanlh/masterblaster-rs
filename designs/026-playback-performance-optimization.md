# 026: Playback Performance Optimization

Created: 20261014
Updated: 20261205

## Status

- [x] A1: Eliminate per-block allocations in `FaustMachine::render`
- [ ] A2: Single-dispatch mono/stereo interpolation in `SampleData::get_stereo_interpolated`
- [ ] A3: Hoist `has_loop()` / `len()` / loop bounds out of the per-sample loop
- [x] A4: Remove the event `.clone()` in the dispatch loop
- [x] A5: Replace `dyn Machine` with a closed-enum `MachineInstance`
- [x] A6: In-place gather (remove the scratch→output copy)
- [x] A7: Lazy `clear_outputs` (only silence buffers actually written)
- [x] M1: Parallel render of independent topo "levels"
- [x] O1: Batch offline rendering into `BLOCK_SIZE` chunks (via the shared live/offline render loop)
- [-] M2: Parallel offline render — **rejected** (export would diverge from playback; see M2)
- [x] T1: Throttle the winit redraw loop during playback (`ControlFlow::Poll` → `WaitUntil`)
- [x] T2: Remove per-frame allocation in `track_position_modeline`
- [ ] T3: Hoist the per-cell clip/pattern lookup in the pattern editor
- [ ] T4: Cache the graph-panel layout (`compute_graph_layers` + node centers)
- [x] D1: Flush Faust denormals (`-ftz 2`, compile cache keyed on arguments)
- [~] D2: Optimise the costliest ports (ScrapMan done, FlaserBox partial, SprayMan open)
- [ ] D3: Flush-to-zero/denormals-are-zero CPU flags on the audio and pool threads (non-Faust code)
- [ ] D4: Re-tune the M1 spawn/dispatch gates now that D1 cut per-DSP cost
- [x] G1: Render live playback on the tick-aligned `BLOCK_SIZE` grid

## Problem

Playback of BMX songs stutters. The audio thread renders 256-frame blocks and must
finish each block within `256 / 44100 ≈ 5.8 ms` to avoid an underrun. Two independent
sources of pressure make that budget hard to hit:

1. **Audio-thread cost.** The Faust effect machines (WahPro2, Reverb 2, Freeverb,
   Filter 2) dominate render cost, and their adapter allocates on the audio thread
   every block. The sample-reading inner loop also re-matches a 4-variant enum and
   re-computes loop metadata once per sample.
2. **UI thread stealing the budget.** During playback the winit loop spins at vsync
   (`ControlFlow::Poll` + `request_redraw` every frame) doing full imgui frames, and
   the graph view runs an O(n²) topo-sort + `HashMap` allocation every frame. This
   competes with the audio thread for the same cores on a thin realtime margin.

The engine *core* is not the problem — it is fast. The problem is the Faust adapter's
allocations, the per-sample redundancy in the channel loop, and the GUI's busy loop.

## Measurements

All numbers from `--release`, on this machine (Intel i7-1068NG7, 4 cores / 8 threads, macOS).

| Benchmark | Path | Faust | Realtime factor |
|-----------|------|-------|-----------------|
| `engine_bench` 10ch × 100×100ms | block (4410 frm) | none | **392×** (25.46 ms / 10 s) |
| `engine_bench` 20ch × 100×100ms | block | none | **209×** (47.89 ms / 10 s) |
| `engine_bench` 10ch + 10 passthrough | block | none | **343×** (29.20 ms / 10 s) |
| `ELYSIUM.MOD` → WAV | frame-by-frame | none (Tracker+AmigaFilter) | **52×** (22.95 s / 1200 s) |
| `Insomnium - Skooled RMX.bmx` → WAV | frame-by-frame | 5 DSPs (2× WahPro2, Reverb 2, Freeverb, Filter 2) | **1.54×** (158.5 s / 244 s) |

Interpretation:

- The block-based engine without Faust runs at 200–390× realtime. This is the
  ceiling; no amount of engine micro-tuning moves the needle for BMX.
- The drop from 52× (MOD) to 1.54× (BMX) isolates the Faust effect cost plus the
  per-frame overhead of the offline path.
- The offline path calls `render_frame()` → `render_block(&mut [buf; 1])`, i.e. **1
  frame per block**. Because `FaustMachine::render` allocates each call (A1), the
  1.54× figure is inflated by ~441k small heap allocations/sec (5 machines × 2 Vec
  allocs × 44100 frames). The realtime path (256-frame blocks) only pays that 172×/sec,
  so realtime is comfortably faster than 1.54× — but the allocation is still real and
  is the single highest-leverage fix for both paths.

A full 100-sample Criterion run for combined A4/A5 on 20261108 measured 27.092 ms
(10ch), 49.857 ms (20ch), and 31.347 ms (10ch + 10 passthrough). The first two showed
no statistically significant change against the saved pre-change baseline; the
passthrough chain improved by 7.3% (p = 0.01), matching the expected static-dispatch
win. A4 alone is unlikely to be visible because events are sparse and its removed
clone is a shallow struct copy.

The priority ordering below is: **A1, T1** (allocation + GUI contention, the direct
stutter causes), then **A2, A3** (per-sample loop), then **T4, T2, T3** (GUI frame
cost), then **A4, A6, A7** (per-block graph overhead), then the larger refactors
**A5, M1, M2**.

## Design

### Part A — audio graph / audio-thread cost

#### A1: Eliminate per-block allocations in `FaustMachine::render`

`crates/mb-faust/src/faust_machine.rs:77-95` builds two `Vec`s on every render call:

```rust
let input_ptrs: Vec<*const f32> = (0..self.dsp.num_inputs).map(...).collect(); // alloc per block
let mut output_ptrs: Vec<*mut f32> = self.output_bufs.iter_mut().map(...).collect(); // alloc per block
```

Both are bounded by `num_inputs`/`num_outputs`, which are fixed at compile time. Hoist
them into fields (`input_ptrs: Vec<*const f32>`, `output_ptrs: Vec<*mut f32>`),
`resize` once in `new`, and only overwrite the pointer values each render. The buffers
themselves (`extra_input_bufs`, `output_bufs`) already reuse capacity across calls, but
the `buf.resize(frames, 0.0)` + `iter_mut().for_each(|s| *s = 0.0)` zeroing (lines
71-74, 88-91) is also redundant: `computeCDSPInstance` overwrites every output sample,
so `output_bufs` never needs zeroing, and `extra_input_bufs` is empty for the current
stereo DSPs (`num_inputs ≤ 2`).

- **Impact**: eliminates every per-block/per-frame allocation and the redundant
  zeroing on the audio thread. Directly responsible for a large slice of the
  stutter on BMX playback, and proportionally speeds up offline WAV export.
- **Risk**: low. Pointer values change when the underlying `AudioBuffer`/`Vec`
  reallocates, but the environment reallocates at most once at init.

#### A2: Single-dispatch interpolation in `get_stereo_interpolated`

`crates/mb-ir/src/sample.rs:127-140` calls `get_mono` twice and `get_right` twice —
four 4-variant `match`es per sample frame — and for mono data computes the same value
twice on two independent lookups. Restructure to `match self` **once** and emit
`(left, right)` in a single dispatch:

- `Mono8`/`Mono16`: interpolate the left value and return `(v, v)`.
- `Stereo8`/`Stereo16`: interpolate left and right independently.

This removes the redundant right-channel read for mono samples (the common case for
MOD and most BMX tracker instruments) and collapses four enum dispatches to one.
(Design 018 tracked this as P2/P7; still open.)

- **Impact**: constant-factor win on the hottest per-sample line
  (`channel.rs:372`), amplified across every playing channel.
- **Risk**: low; behavior-preserving, covered by existing `sample.rs` tests.

#### A3: Hoist loop metadata out of the per-sample loop

`crates/mb-engine/src/channel.rs:378-381` re-evaluates `sample.has_loop()`
(recomputing `loop_type != None && loop_end > loop_start`) and `sample.len()` (another
enum match) **per sample**, though both are constant for the life of a note. Resolve a
small `SampleRender { has_loop, loop_start, loop_end, loop_len, len }` struct once at
NoteOn (or once per `render_block`) and index it inside the loop.

- **Impact**: removes two per-sample branches/enum matches from every playing channel.
- **Risk**: low; the resolved values change only on NoteOn/sample switch, both of which
  already flow through the NoteOn path.

#### A4: Remove the event `.clone()` in dispatch

`crates/mb-engine/src/mixer.rs` cloned each `Event` before dispatch because
`self.event_buf` (borrowed for iteration) and `self.machines` (mutably borrowed inside
`dispatch_event`) could not both be held. The implemented fix uses `core::mem::take`
to move the buffer out, dispatches borrowed events in order, then restores the same
`Vec` and its reserved allocation. (Design 018 P5.)

- **Impact**: removes one shallow struct copy per event per sub-block; the current
  `Event` payload does not heap-allocate when cloned. Smaller than A1–A3 because
  events are sparse relative to samples.
- **Risk**: low; dispatch does not re-enter event draining, and existing event-order
  and allocation-guard tests cover the transformation.

#### A5: Replace `dyn Machine` with a closed-enum `MachineInstance`

`mixer.rs` dispatched every node render through a `Box<dyn Machine>` vtable. Machine
storage is now `Vec<Option<MachineInstance>>`, with exhaustive `match` delegates for
`AudioStream` and `Machine` and an inlineable `render` entry point:

```rust
enum MachineInstance {
    Tracker(TrackerMachine),
    AmigaFilter(AmigaFilter),
    Passthrough(PassthroughMachine),
    #[cfg(feature = "faust")]
    Faust(FaustMachine),
}
```

(Design 018 P8.) The `Machine` trait and metadata moved to `mb-ir::machine` and are
re-exported from `mb_engine::machine`. This breaks the would-be dependency cycle:
`mb-faust` depends only on the trait in `mb-ir`, while `mb-engine`'s optional `faust`
feature depends on the concrete `FaustMachine`. `mb-master` and Faust benchmarks wrap
created DSPs in `MachineInstance::Faust`; `create_faust_machine` now returns the
concrete type. The cold `Engine::machine()` test accessor retains its `&dyn Machine`
compatibility view, but no hot-path storage or call uses a trait object.

- **Impact**: removes the indirect call and `Box` allocation per node, with the largest
  measured benefit on the 10-passthrough chain. Also gives M1 a concrete `Send` payload.
- **Risk**: medium-large — arbitrary downstream `Machine` implementations can no longer
  be injected; `with_machines`, `replace_machine`, and the Faust factory intentionally
  expose the closed set instead.

#### A6: In-place gather (remove scratch→output copy)

**Delivered via the M1 step-2 restructure.** The acyclic level path gathers each node's
inputs directly into its own `work[node]` buffer, machines render in place, and an O(1)
`mem::swap` with `node_outputs[node]` publishes the result — the scratch round-trip and
its per-node copy are gone. Only the defensive cyclic-graph legacy path still uses
`scratch` + `copy_scratch_to_output`.

`render_machine_block` (mixer.rs:330-347) gathers inputs into a separate `scratch`
buffer, runs the machine into it, then copies scratch back into
`node_outputs[node]` — an O(frames × 2) copy per node per block. In the common case of
a node with exactly one input (the Tracker→Filter→Master chain), `gather_inputs`
already `silence()`s the scratch then adds one source; doing this into the node’s own
output buffer (dest = src when there is a single unity-gain input) removes the scratch
round-trip. For multi-input nodes, keep the scratch but skip the final copy when
`render` can target the node output directly. (Design 018 Q2.)

- **Impact**: removes per-node-per-block memcpy of 256×2 f32.
- **Risk**: low-medium; needs care around borrows (same reason the scratch exists) and
  around the Master node, which already gathers into scratch then copies.

#### A7: Lazy `clear_outputs`

**Delivered via the M1 step-2 restructure (stronger than lazy).** On the acyclic level
path the global `clear_outputs` pass is gone entirely: `gather_inputs` silences each
`work[node]` before mixing (so a node with no inputs still produces silence), every
level node writes its buffer every sub-block, and the swap publishes it — nothing stale
can be read. `clear_outputs` remains only for the cyclic-graph legacy path.

`graph_state.rs:40-44` silences **every** `node_outputs` buffer on every sub-block —
including nodes that are passthrough or that every consumer overwrites. Most buffers
are fully rewritten by their node’s render before any consumer reads them, so the
memset is wasted. Track which buffers are stale (or restructure so each node writes its
entire buffer) and silence only what is read before it is written. (Design 018 Q4.)

- **Impact**: removes an O(nodes × frames × 2) memset per sub-block on large BMX graphs.
  Low for MOD’s 3-node chain, meaningful for 20+ node BMX graphs.
- **Risk**: low-medium; the classic "uninitialized output read" hazard must be covered by
  tests (a node with no inputs must still produce silence).

### Part B — multithreading

#### M1: Parallel render of independent topo levels

Implemented in the planned two stages: the buffer restructure first (which also
delivered A6 and most of A7), threading second.

1. **Levels are precomputed in `GraphState::from_graph`.** A scan of the stable
   `topo_order` assigns each node `depth = 1 + max(depth[preds])` (zero for sources),
   producing `topo_levels: Vec<Vec<NodeId>>` (stable within a level),
   `max_level_width`, and a `cyclic` flag when the topo result is partial. Cyclic
   graphs render through the untouched legacy serial scratch path
   (`render_graph_block_legacy`); residual cycle nodes stay silent and no feedback
   semantics are invented. All sorting and allocation stay at graph construction.
2. **One work buffer per node.** Per level, the audio thread gathers every node's
   inputs into `work[node]` in stable connection order (silencing first — Tracker
   accumulates with `+=`), machines render those disjoint buffers in place, and
   `work[node]` swaps with `node_outputs[node]` at the level barrier. Bypassed machine
   nodes are explicitly silenced; a missing machine retains the gathered input; Master
   stays a gather-only node. Because every level node's buffer is freshly written
   each sub-block, the acyclic path needs neither the shared scratch round-trip (A6)
   nor the global `clear_outputs` memset (A7). Serial output verified **bit-identical**
   to the legacy path on ELYSIUM.MOD and the Insomnium, tribal-60, Endorphin Rush and
   Voices BMX graphs (8 s each, Faust machines loaded, across tick/event boundaries).
3. **A small persistent pool (`crates/mb-engine/src/pool.rs`, std only).** Workers
   spawn at engine construction — before the audio thread enters its allocation
   guard — auto-sized to `min(3, max_level_width - 1, cores - 1)` with
   `max_level_width` job slots preallocated. Dispatch is a generation/claim
   protocol: the audio thread arms CAS-claimable slots, publishes a generation under
   a condvar, runs unclaimed jobs itself, and blocks on an acquire completion
   barrier, so a level always finishes even if no worker wakes and generations never
   overlap. Lifetime-erased `RenderJob` pointers are confined to the pool module,
   with disjoint per-node machine/buffer ownership until the barrier; workers run
   only `MachineInstance::render` — JIT, event/tick dispatch, parameter changes and
   machine replacement stay on the audio thread. A panicking machine is captured and
   re-raised on the audio thread after the barrier instead of deadlocking playback.
   **Gotcha found in implementation:** std `Mutex`/`Condvar` lazily heap-allocate
   their pthread objects on first lock/notify (`OnceBox`; 64 B on macOS), which
   aborts inside an `assert_no_alloc` guard — the pool warms every sync object at
   construction, and the mb-faust alloc test guards the invariant against future
   std changes.
4. **Conservative serial fallbacks.** Serial for: `no_std`; cyclic graphs; sub-blocks
   under `MIN_PARALLEL_FRAMES = 64` (1-frame offline `render_frame()` never
   dispatches); and levels whose estimated work `expensive_jobs × frames` is under
   `MIN_PARALLEL_WORK = 5 × 256`. The work gate is deliberately stronger than the
   originally planned "≥ 2 expensive jobs": measured dispatch latency (~60 µs
   condvar wake per level on this x86_64/Rosetta toolchain) made 4-branch Faust
   levels break-even-to-worse, while 8-branch levels win 14–20%. For the same
   reason the auto pool only spawns when some level holds ≥
   `MIN_PARALLEL_EXPENSIVE = 5` expensive (Tracker/Faust) machines — graphs that can
   never dispatch get no parked threads at all. `Engine::set_render_workers(n)` /
   `render_workers()` provide forced-serial (0) and fixed worker counts for tests
   and benchmarks (setup-time API; spawning allocates).
5. **Every job is guarded.** Under `alloc_check` each job body is individually
   wrapped in `assert_no_alloc` — its state is thread-local and does not propagate
   from the audio thread. Pool slots, job list, levels and work buffers are all
   allocated at init; FaustMachine's buffers were already pre-sized by A1.

Measurements (full-mode Criterion, 16 × 256-frame blocks per iteration):
`faust_engine_parallel_8` serial 5.87 ms → 4.70 ms with 3 workers (−20%), 5.03 ms
with 1 (−14%); `faust_engine_parallel_4` is gate-held at serial timings (auto mode
spawns no pool for it); `faust_engine_deep_4/8` and the `engine_bench` topologies
are unchanged (no wide levels → no pool). The bench sweep
`faust_engine_parallel_{4,8}_{serial,w1,w2,w3}` replaces the old auto-mode
`parallel_4/8` benches.

Tests: level-plan unit tests (linear, fan-out, diamond, longest-path, duplicate
edges, orphan, master-only, cycle, self-loop); pool mechanics (stateful
AmigaFilter jobs bit-exact vs serial twins, exactly-once execution, chunked levels,
zero workers, a 200-generation barrier hammer, repeated drop/join); engine-level
bit-exact serial-vs-parallel on a six-tracker graph across mixed block sizes,
tick/event boundaries, mid-render bypass and pool restarts; stateful Faust
(3× WahPro2 + 3× Reverb 2) bit-exact serial-vs-parallel over 64 blocks; and
guarded allocation-free parallel renders on both the Faust and tracker graphs
(worker-side guards included via `alloc_check` on the mb-faust dev-dependency).

Caveat: each `TrackerMachine` still owns all of its channels. The win is parallel
source/effect branches in real BMX graphs such as Insomnium, not the synthetic linear
chains. A larger follow-on could split trackers per track so each track and its FX
chain can stay on one worker. Follow-on tuning ideas: adaptive spin-then-park
workers to cut the ~60 µs wake latency (at a CPU-burn cost), and per-machine cost
estimates instead of a flat expensive count in the work gate.

- **Impact**: measured −14–20% block-render time on wide Faust levels; zero on the
  three `engine_bench` topologies, the deep Faust chains, and the direct Faust
  micro-benchmarks (no pool spawns for any of them).
- **Risk**: medium — mitigated by the bit-exact output gates, worker-side allocation
  checks, panic capture, and the conservative spawn/dispatch gates: any graph that
  cannot show a measured win never gets a pool.

#### O1: Batch offline rendering (higher benchmark priority than M1)

**Done (2026-12-05), differently from the plan below:** offline export now uses the live playback loop itself (`render_grid_blocks`), so its samples match playback rather than the old frame-by-frame export. See G1.

`render_song_frames` still calls `render_frame()` for every sample, even after A1/A4/A5.
Render reusable `BLOCK_SIZE` chunks instead, appending up to 256 frames per iteration.
Add an engine API such as `render_block_until_finished(&mut [[f32; 2]]) -> usize` so
song-end handling returns the exact frame count rather than appending as many as 255
extra tail frames. Verify identical samples **and output length** against the old path.

This removes up to 256× graph traversals, clear/gather passes, and Faust call overhead
on WAV export, and gives any later parallel work useful block sizes. The current
quick-mode WahPro2 micro-benchmark makes the call-overhead scale concrete: 256 separate
1-frame calls at 311.81 ns each cost about 79.8 µs, versus 45.89 µs for one 256-frame
call (an estimated 42% reduction before counting graph-walk savings). O1 should affect
offline benchmarks more than M1 and avoids M2's stateful-effect seam problem. For the
existing synthetic suite, A2/A3 are the next wins for 10ch/20ch, while per-node
work/swap plus lazy clearing is the next win for the serial passthrough/deep chains.
None of those paths benefits from M1; only `faust_engine_parallel_4/8` directly measures
its intended advantage.

#### M2: Parallel offline render

**Rejected (2026-12-05):** time-partitioned export with warm-up priming renders differently from live playback, which breaks the CLAUDE.md "Test What Runs" rule (snapshot tests must exercise the playback path). Export speed comes from the shared block loop (O1) and the DSP work in Part D instead.

`render_song_frames` (mb-master `lib.rs:492-503`) renders frame-by-frame serially. For
WAV export only (not needed for live playback), try block-level parallelism: divide the
song into time segments, render each on its own `Engine`, concatenate. Stateful effects
(reverbs) need priming — start each segment a fixed "warm-up" ahead and discard the
warm-up frames — or remove time-partitioning and instead parallelize across independent
track sub-graphs within a single shared engine as in M1. Lower priority: the pain is
live playback, and offline export only needs to be "fast enough".

- **Impact**: nice-to-have; ~N× wall-clock on offline export for stateful-DSP songs.
- **Risk**: medium (state-priming correctness is easy to get subtly wrong).

### Part D — DSP cost and block-grid fidelity

#### D1: Flush Faust denormals

Reverb, delay and filter tails decay into subnormal floats, which x86 processes many times slower than normal floats. Nothing flushed them, so a song's cost rose as its effects went quiet. `compile_arguments` now passes `-ftz 2` (Faust's bitmask flush-to-zero in every recursive signal), and the machine-code cache key includes the compile arguments so factories built without it are not reused.

- **Measured** (House – Yeah Yeah, 53 effects): mean 256-frame block 2.98 → 0.40 ms, blocks over the 5.8 ms budget 21 → 0. Open Thoughts: 2.77 → 1.32 ms, 757 → 0 over budget. WAV export CPU time ~2.3× lower.
- **Fidelity**: output differs by ≤ 1 LSB (16-bit) on ~0.14% of samples; all port tests pass.

#### D2: Optimise the costliest ports

`cargo run --release -p mb-faust --example port_costs -- costs faust/` ranks every port by CPU per second of audio on a never-silent test signal; `-- diff old.dsp new.dsp` checks an optimisation leaves the output unchanged. Three ports dominate (2026-12-05, before D2): ScrapMan ~70 ms/s, SprayMan ~50–65 ms/s, FlaserBox ~48 ms/s. Everything else is under 12 ms/s (WahPro/WahPro2 ~12, most under 7).

Done, bit-identical on the test signal:

- **ScrapMan → ~35 ms/s.** Each of the 24 voices re-hashed its grain index with `sin()` every sample. The hashes are now computed once per sample at the scheduler and latched per voice at grain start.
- **FlaserBox → ~41 ms/s.** Faust inlined the phaser coefficient's division `(1−a)/(1+a)` into all 48 all-pass stages (96 serial divides per sample). An identity `max(-1, c)` stops the inlining.

Tried, no measurable gain: single-`sin` or polynomial envelopes in ScrapMan, removing SprayMan's per-voice `pow(2, -k)`, Faust `-vec` (20–80% slower on these three), `-mcd 0`, and held reciprocals in SprayMan's envelope (inconclusive under system load, not bit-identical).

Remaining cost:

- **FlaserBox:** the 48-stage phaser chain is ~70% of its cost (12 stages: 41 → 19 ms/s). All 48 are computed because `select2` evaluates both branches; making only `Stages` stages run needs a structural change, e.g. Faust `ondemand` or a native Rust phaser.
- **ScrapMan / SprayMan:** cost scales linearly with the 24-voice pool (12 voices ≈ half) and is spread across per-voice bookkeeping. Idle voices still compute every sample. The same structural options apply.

#### D3: CPU flush-to-zero flags on render threads

MXCSR FTZ/DAZ (FPCR.FZ on ARM) are per-thread, so they must be set on the audio thread and every M1 pool worker. Only non-Faust code benefits after D1.

#### D4: Re-tune the M1 gates

The M1 work thresholds were measured before D1 made each DSP ~7× cheaper; re-measure whether the pool still pays for itself.

#### G1: Live playback on the tick-aligned block grid

Buzz calls machines with blocks of up to 256 samples on a grid that restarts at every tick, and the ports model that grid (control updates per block, silent-block cuts). The live loop also cut blocks every 441 frames for 10 ms position reports, shifting the grid off the tick. `Engine::frames_until_block_boundary` now gives the frames to the next grid boundary (next `BLOCK_SIZE` multiple from the tick start, or the tick end), the loop renders exactly that, and the position is stored after every block (≤ 5.8 ms cadence).

Invariant: ∀ live block b, b.start − tick_start(b) ≡ 0 (mod BLOCK_SIZE) ∧ 1 ≤ b.len ≤ min(BLOCK_SIZE, tick_end(b) − b.start).

Offline export now runs through the same `start_engine` and `render_grid_blocks` as live playback (see CLAUDE.md "Test what runs"), so snapshot tests exercise the live block grid. Like playback, export stops at the end of the block in which the song end is detected (up to `BLOCK_SIZE − 1` frames later than the old frame-by-frame export, which ran 1 frame past the last tick).

### Part C — UI jank

#### T1: Throttle the redraw loop during playback

`src/main.rs` `about_to_wait` sets `ControlFlow::Poll` and `request_redraw()` every
frame while playing, so the GUI renders full imgui frames at vsync (~60 fps)
continuously, competing with the audio thread. The position modeline only needs
~10 updates/sec (`report_interval = sample_rate / 100`). Switch playback to
`ControlFlow::WaitUntil(now + ~33-100ms)` and only `request_redraw` when a redraw is
actually due (or when the position report ticks). Idle already uses a 250 ms
`WaitUntil`; playback should not be the *most* aggressive loop.

- **Impact**: directly reduces the CPU the GUI steals from the audio thread — the most
  likely co-cause of the "easy to stutter" report, alongside A1.
- **Risk**: low; purely a scheduling change, no rendering logic touched.

#### T2: Remove the per-frame allocation in the modeline

`src/ui/mod.rs:176-177` builds `Vec<Option<TrackPlaybackPosition>>` every frame to
decide whether the cached modeline string changed:

```rust
let positions: Vec<Option<mb_ir::TrackPlaybackPosition>> = (0..song.tracks.len()).map(...).collect();
```

Reuse a scratch `Vec` (cleared and refilled), or compare the underlying packed
`AtomicU64` positions directly so no allocation happens at all in the common unchanged
case.

- **Impact**: removes per-frame heap traffic on the GUI thread.
- **Risk**: low.

#### T3: Hoist the per-cell clip/pattern lookup

`src/ui/pattern_editor.rs:180-185` re-walks
`song.tracks.get(..).and_then(..).and_then(..).filter(..).map(..)` for **every visible
cell every frame**. The clip (and thus its pattern) is fixed for the whole grid render.
Obtain the `&Pattern` once before the cell loop and index `p.cell(row, ch)` directly.

- **Impact**: removes 4+ chained lookups per visible cell; meaningful on wide patterns.
- **Risk**: low.

#### T4: Cache the graph-panel layout

`src/ui/graph.rs::graph_panel` calls `compute_graph_layers` (an **O(n²)** Kahn sort that
rescans `graph.connections` inside the queue loop) and `compute_node_centers` (a
`HashMap` allocation) **every frame** the Graph view is shown. The graph is static
between load/edit. Compute `layers` + `centers` once into `GuiState` and invalidate via
the existing `invalidate_caches()` (same pattern as `seq_lookups`). Per-frame draw then
only emits `DrawList` primitives from the cached layout.

- **Impact**: large for anyone keeping the Graph view open during playback — currently
  the most wasteful per-frame work in the UI.
- **Risk**: low.

## Changes by file

- `crates/mb-faust/src/faust_machine.rs` — A1 (hoisted pointer `Vec`s, drop redundant zeroing).
- `crates/mb-ir/src/sample.rs` — A2 (single-dispatch interpolation).
- `crates/mb-engine/src/channel.rs` — A3 (hoist loop metadata).
- `crates/mb-engine/src/mixer.rs` — A4 (event clone), A6 + M1 (level gather/render/swap,
  parallel dispatch gates, `set_render_workers`/`render_workers`).
- `crates/mb-engine/src/graph_state.rs` — A7 + M1 (`topo_levels`, `cyclic`,
  `max_level_width`, per-node `work` buffers).
- `crates/mb-engine/src/pool.rs` — M1 (persistent render worker pool, std only).
- `crates/mb-faust/tests/parallel_render.rs` — M1 (stateful-Faust serial-vs-parallel
  bit-exactness; allocation-free parallel renders incl. worker guards; needs
  `alloc_check` on the mb-engine dev-dependency).
- `crates/mb-faust/benches/faust_render.rs` — M1 (`parallel_{4,8}_{serial,w1,w2,w3}`
  worker sweep).
- `crates/mb-ir/src/machine.rs` — A5 (shared trait/metadata, avoiding a Faust dependency cycle).
- `crates/mb-engine/src/machine.rs` (+ `machines/*`, `mb-master`, `mb-faust`) — A5 (closed enum).
- `crates/mb-master/src/lib.rs` — O1 (batched offline render), M2 (parallel offline render).
- `src/main.rs` — T1 (throttle redraw).
- `src/ui/mod.rs` — T2 (modeline scratch).
- `src/ui/pattern_editor.rs` — T3 (hoist pattern lookup).
- `src/ui/graph.rs` — T4 (cached layout).

## Edge cases

- **Allocation-free guarantee.** `render_block` is wrapped in `assert_no_alloc` under
  `alloc_check`. A1 and A4 must remain allocation-free. M1’s thread pool and jobs must
  be allocated at init, and each worker needs its own allocation guard because the
  assertion's thread-local state does not propagate from the audio thread.
- **Single-input vs multi-input nodes (A6).** A node with zero inputs must still produce
  silence (lazy clear must not leak stale audio).
- **Level parallelism and feedback cycles (M1).** `topological_sort` already defensively
  returns a partial result on cycles; level partitioning must not deadlock or reorder a
  cycle that FM feedback would rely on. None of the current MOD/BMX fixtures use cycles.
- **Stateful effects under M2.** Reverbs/EQ state must be primed per segment or the seams
  are audible.
- **`dyn Machine` removal (A5).** `Engine::replace_machine` and Faust injection in
  `build_machines` are the two extension points that must convert to `MachineInstance`.
- **Graph layout cache invalidation (T4).** Must invalidate on song load, `new_song`,
  and any edit that touches `graph.connections` (currently only structure edits).

## Verification

1. `make ci` still green (all workspace tests, GUI tests, benchmarks).
2. Re-run the three `engine_bench` cases after A2/A3/A4/A6/A7 — expect a measurable drop,
   and zero regressions on the synthetic (non-Faust) path.
3. Re-time `mb-cli` WAV export of `ELYSIUM.MOD` and `Insomnium - Skooled RMX.bmx`;
   the BMX case should climb well above 1.54× realtime purely from A1 (allocation removal).
4. `alloc_free.rs` snapshot/tests continue to pass with `alloc_check` enabled, proving A1
   and A4 keep the audio thread allocation-free even with Faust machines loaded.
5. Playback smoke test: load a multi-WahPro2 BMX, play, and confirm no underruns with the
   GUI idle and with the Graph view open (exercises T1/T4).
6. For O1: compare old/new offline f32 output and exact output length, then re-time WAV
   export before attempting M2.
7. For M1: **done** — level execution dispatch was verified with a temporary counter
   (`parallel_8_w2`: 15 dispatches per 16 blocks; gated `parallel_4_w2`: 0); exact
   serial/parallel output and worker-side allocation checks live in
   `crates/mb-faust/tests/parallel_render.rs` and the mb-engine mixer/pool tests;
   `faust_engine_parallel_8` scales −14–20% with workers while `parallel_4` stays at
   serial timings by gate; `engine_bench`, `faust_engine_deep_*` and the direct
   `faust_render_*` cases show no regression (no pool spawns for them).

## Relationship to other designs

- Extends [018-audio-hot-path-optimizations](018-audio-hot-path-optimizations.md): A2 =
  018-P2/P7, A4 = 018-P5, A5 = 018-P8, A6 = 018-Q2, A7 = 018-Q4, A3 = 018-Q5. This doc
  re-prioritises the still-open items against fresh measurements.
- Complements [024-eager-faust-compilation](024-eager-faust-compilation.md): that design
  fixed *load* latency (JIT on Play); this one fixes steady-state *render* cost of the
  same Faust machines.
- M1/M2 share the "level parallelism" idea with the graph runtime in
  [013-voice-pool-architecture](013-voice-pool-architecture.md) (voice pool threading),
  though orthogonal to it.

## Open questions

- Is the per-pattern vs per-track split of `TrackerMachine` (the M1 follow-on) worth the
  refactor, given MOD/Buzz both serialise through it today?
- Do we drop M2 (offline parallelism) entirely until stateful-effect priming is proven,
  since offline export is not the reported pain?
- Should the GUI thread get OS-level priority/affinity separation from the audio thread
  (e.g. pin the audio thread, or set a higher thread priority) instead of only throttling
  redraw? macOS scheduling makes this hard to control portably via `std`.