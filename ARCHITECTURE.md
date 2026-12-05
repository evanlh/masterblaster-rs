# Architecture

This document describes the current workspace crates, their dependency direction,
and the constraints at each layer. It reflects the manifests rather than the older
conceptual diagrams in the design documents.

## Crate dependency tree

An indented entry is a direct dependency of the entry above it. Shared dependencies
are expanded in each branch. Only workspace dependencies are shown.

```text
masterblaster (GUI library/executable and mb-cli)
+-- mb-ir
`-- mb-master
    +-- mb-ir
    +-- mb-formats
    |   `-- mb-ir
    +-- mb-audio (no workspace dependencies)
    +-- mb-engine
    |   +-- mb-ir
    |   `-- mb-faust [optional: mb-engine/faust]
    |       `-- mb-ir [std]
    `-- mb-faust [optional: mb-master/faust]
        `-- mb-ir [std]
```

Without Faust, `mb-engine` depends only on `mb-ir` within the workspace. With the
root package's default `faust` feature, the optional edges are enabled as follows:

```text
masterblaster/faust [enabled by default]
`-- mb-master/faust
    +-- mb-faust
    `-- mb-engine/faust
        +-- mb-faust
        `-- mb-engine/std
            `-- mb-ir/std
```

Development-only edges do not participate in the runtime dependency graph:

```text
masterblaster --dev--> mb-engine and mb-formats (integration tests)
mb-faust     --dev--> mb-engine with faust (engine-level Faust benchmarks)
```

The latter permits a development-only cycle through `mb-engine`'s optional Faust
dependency; there is no runtime package cycle.

## Crates and their restrictions

### `mb-ir`

- **Purpose:** The shared data model: songs, patterns, instruments, samples, events,
  audio graphs, planar `AudioBuffer`s, audio traits, and the `Machine` trait/metadata.
- **Dependencies:** No workspace dependencies; only `arrayvec` and `libm`.
- **Restrictions:** With its default `std` feature disabled, this crate is `no_std`.
  It still uses `alloc`, so `no_std` does not mean allocation-free or heap-free.
  Keep platform APIs, file I/O, audio devices, GUI code, and concrete DSP out of this
  crate. It must remain the leaf that other layers can share.

### `mb-engine`

- **Purpose:** Scheduling, tick/event processing, channel playback, graph traversal,
  mixing, and built-in machines. Hot-path machine calls use the closed
  `MachineInstance` enum rather than trait objects. The graph renders as precomputed
  topological levels: each level gathers into per-node work buffers, renders them,
  and swaps into `node_outputs`. Under `std`, levels with enough estimated work
  dispatch to a small persistent render pool (`pool.rs`, design 026 M1) created at
  engine construction; workers run only `MachineInstance::render` on disjoint
  machine/buffer pairs between level barriers, and cyclic graphs, narrow levels, and
  small sub-blocks stay serial.
- **Dependencies:** `mb-ir` and `heapless`; optionally `assert_no_alloc` and
  `mb-faust`. The `faust` feature implies `std`.
- **Restrictions:** The non-Faust engine is intended to remain `no_std + alloc`; use
  `core` and `alloc`, not desktop services. After initialization and scheduling,
  `render_block` and everything it calls must not heap-allocate. Preallocate event
  and audio buffers, and use `alloc_check` plus `tests/alloc_free.rs` to enforce the
  boundary. Initialization, song loading, and explicitly offline APIs may allocate.
  The render pool extends the boundary to worker threads: pool threads, job slots,
  and all sync objects (including the lazily allocated pthread objects inside std
  `Mutex`/`Condvar`, warmed at construction) exist before the audio loop enters its
  guard, and under `alloc_check` every job body carries its own guard because the
  assertion's thread-local state does not cross threads.

### `mb-formats`

- **Purpose:** Byte-oriented MOD and BMX loaders plus WAV loading/encoding, producing
  or consuming `mb-ir` data.
- **Dependencies:** `mb-ir` and `binrw`.
- **Restrictions:** Parsing and encoding are setup/offline operations and may allocate.
  Keep playback, DSP, device access, and GUI concerns out of this crate. Format code
  should transform bytes to/from IR without depending on the engine or controller.

### `mb-audio`

- **Purpose:** Desktop audio output through CPAL, with an interleaved stereo `f32`
  ring buffer between the render thread and the device callback.
- **Dependencies:** No workspace dependencies; uses `cpal` and `ringbuf` directly.
- **Restrictions:** This layer is `std`-only. Device discovery, stream construction,
  and ring-buffer allocation happen before steady-state playback. The CPAL callback
  must stay small and bounded: pop samples, fill underruns with silence, and wake the
  producer. Do not add DSP, JIT work, blocking locks, or heap allocation to it.

### `mb-faust`

- **Purpose:** libfaust JIT compilation, machine-code caching, parameter discovery,
  the Buzz-machine registry, and `FaustMachine` adaptation to `AudioStream`/`Machine`.
- **Dependencies:** At runtime only `mb-ir` (with `std`) within the workspace, plus
  `dirs`, `md5`, and the system libfaust. `mb-engine` is development-only for tests
  and benchmarks.
- **Restrictions:** This layer requires `std` and libfaust. JIT, cache access, and DSP
  initialization belong outside the audio render loop. `FaustMachine::render` must
  remain allocation-free by reusing its pointer arrays and audio buffers. The
  libfaust test suite runs single-threaded because the library is not globally
  thread-safe. Compiled instances are transferable between threads (`Send`) but are
  not concurrently accessed through shared references (`Sync`); render each instance
  on only one thread at a time.

### `mb-master`

- **Purpose:** The headless `Controller`: song/edit ownership, machine construction,
  realtime thread management, CPAL orchestration, and offline rendering/WAV export.
- **Dependencies:** `mb-ir`, `mb-engine`, `mb-formats`, and `mb-audio`; optionally
  `mb-faust`. Its `faust` feature also enables `mb-engine/faust`.
- **Restrictions:** This layer is `std`-only and must remain independent of the GUI.
  Machine construction, JIT, stream setup, file access, and offline output allocation
  stay outside the guarded realtime loop. The audio loop uses preallocated batches
  and `alloc_guard`; setup or edit-draining operations that may allocate must be
  explicitly isolated with `alloc_permit` when `alloc_check` is active.

### `masterblaster` (root package)

- **Purpose:** The imgui/winit desktop application, shared GUI library, `mb-cli`, and
  end-to-end integration tests.
- **Dependencies:** `mb-master` and `mb-ir` at runtime; `mb-engine` and `mb-formats`
  are development-only. Native GUI dependencies and `png` for the test harness are
  also rooted here.
- **Restrictions:** This layer is `std` and native-desktop-only. UI work, allocations,
  and file dialogs belong on the control/UI thread, never in audio rendering. The
  default `faust` feature forwards through `mb-master`; `alloc_check` forwards to the
  controller/engine, and `test-harness` enables headed GUI tests.

## Dependency and realtime rules

1. **Keep the runtime graph acyclic.** `mb-ir` is the leaf. Shared machine traits live
   there specifically so `mb-faust` need not depend back on `mb-engine`.
2. **`no_std` and allocation-free are separate constraints.** The IR and non-Faust
   engine may use `alloc`; the realtime phase additionally promises not to allocate
   after its buffers and machines have been initialized.
3. **Allocate at phase boundaries.** Song loading, parsing, JIT, stream setup, and
   offline rendering may allocate. Audio callbacks and steady-state block rendering
   may not.
4. **Keep platform boundaries explicit.** Formats transform bytes, the engine renders
   buffers, `mb-audio` talks to devices, `mb-master` coordinates threads, and the root
   package owns the UI. Avoid upward dependencies that blur those responsibilities.

Current caveat: `mb-ir --no-default-features` passes its `no_std` check. The standalone
`mb-engine --no-default-features` check still needs pre-existing cleanup of ungated
`vec!` and `eprintln!` uses; its `no_std` compatibility is an architectural boundary,
not currently a passing build guarantee.
