//! Runtime state for audio graph traversal.

use alloc::vec;
use alloc::vec::Vec;

use mb_ir::{AudioBuffer, AudioGraph, BLOCK_SIZE, NodeId};

/// Runtime state for the audio graph during playback.
pub struct GraphState {
    /// Output buffer for each node (indexed by NodeId).
    pub node_outputs: Vec<AudioBuffer>,
    /// Pre-computed topological traversal order (sources first, Master last).
    pub topo_order: Vec<NodeId>,
    /// Kahn levels partitioning `topo_order`: nodes in level k only consume
    /// outputs from levels < k, so every level renders as an independent set
    /// (design 026 M1). Nodes keep their relative `topo_order` position.
    pub topo_levels: Vec<Vec<NodeId>>,
    /// True when the graph contains a cycle and `topo_order` is partial.
    /// Cyclic graphs render through the legacy serial path.
    pub cyclic: bool,
    /// Width of the widest level; sizes per-level job storage and the worker pool.
    pub max_level_width: usize,
    /// Scratch buffer for gather_inputs on the legacy cyclic path.
    pub scratch: AudioBuffer,
    /// Per-node work buffer (indexed by NodeId). Each level gathers inputs into
    /// `work`, machines render it in place, then `work` swaps with
    /// `node_outputs`. Disjoint per-node buffers are what make level-parallel
    /// rendering safe, and the swap removes the old scratch→output copy (A6).
    pub work: Vec<AudioBuffer>,
    /// Pre-indexed connections by destination node: `conn_by_dest[node_id] = [(from, gain)]`.
    /// Gains are precomputed to linear scale at init time.
    pub conn_by_dest: Vec<Vec<(NodeId, f32)>>,
}

impl GraphState {
    /// Build graph state from an AudioGraph, computing the topological order,
    /// its level partition, and pre-indexing connections by destination with
    /// precomputed gains. All sorting and allocation happen here, never during
    /// rendering.
    pub fn from_graph(graph: &AudioGraph) -> Self {
        let topo_order = topological_sort(graph);
        let n = graph.nodes.len();
        let conn_by_dest = index_connections_by_dest(graph, n);
        let (topo_levels, cyclic) = compute_levels(&conn_by_dest, &topo_order, n);
        let max_level_width = topo_levels.iter().map(Vec::len).max().unwrap_or(0);
        let frames = BLOCK_SIZE as u16;
        Self {
            node_outputs: (0..n)
                .map(|_| AudioBuffer::new(2, frames))
                .collect(),
            topo_order,
            topo_levels,
            cyclic,
            max_level_width,
            scratch: AudioBuffer::new(2, frames),
            work: (0..n)
                .map(|_| AudioBuffer::new(2, frames))
                .collect(),
            conn_by_dest,
        }
    }

    /// Reset all node output buffers to silence.
    pub fn clear_outputs(&mut self) {
        for output in &mut self.node_outputs {
            output.silence();
        }
    }
}

/// Topological sort via Kahn's algorithm.
///
/// Returns nodes ordered so that every source appears before its consumers.
/// For a typical MOD file: [Chan0, Chan1, Chan2, Chan3, Master].
pub fn topological_sort(graph: &AudioGraph) -> Vec<NodeId> {
    let n = graph.nodes.len();
    if n == 0 {
        return Vec::new();
    }

    // Build in-degree map
    let mut in_degree = vec![0u32; n];
    for conn in &graph.connections {
        if (conn.to as usize) < n {
            in_degree[conn.to as usize] += 1;
        }
    }

    // Seed queue with zero in-degree nodes
    let mut queue: Vec<NodeId> = (0..n as NodeId)
        .filter(|&id| in_degree[id as usize] == 0)
        .collect();

    let mut result = Vec::with_capacity(n);

    while let Some(node_id) = queue.pop() {
        result.push(node_id);

        // Decrement in-degree of successors
        for conn in &graph.connections {
            if conn.from == node_id && (conn.to as usize) < n {
                in_degree[conn.to as usize] -= 1;
                if in_degree[conn.to as usize] == 0 {
                    queue.push(conn.to);
                }
            }
        }
    }

    // If result.len() < n, there's a cycle — return what we have (defensive)
    result
}

/// Partition `topo_order` into Kahn levels: `level(node) = 1 + max(level(preds))`,
/// sources at level 0. Nodes within a level keep their relative `topo_order`
/// position, so gathering and rendering a level in order is deterministic.
///
/// The second return value is `true` when `topo_order` is partial (the graph has
/// a cycle); cycle-residual nodes are excluded from every level and the renderer
/// keeps such graphs on the serial legacy path — no feedback semantics are
/// invented for them (design 026 M1).
fn compute_levels(
    conn_by_dest: &[Vec<(NodeId, f32)>],
    topo_order: &[NodeId],
    node_count: usize,
) -> (Vec<Vec<NodeId>>, bool) {
    let cyclic = topo_order.len() < node_count;
    let mut level_of = vec![0u32; node_count];
    let mut levels: Vec<Vec<NodeId>> = Vec::new();
    for &node in topo_order {
        // Predecessors were already assigned their level (topo order).
        let preds = conn_by_dest.get(node as usize).map(Vec::as_slice).unwrap_or(&[]);
        let level = preds
            .iter()
            .filter(|&&(from, _)| (from as usize) < node_count)
            .map(|&(from, _)| level_of[from as usize] + 1)
            .max()
            .unwrap_or(0);
        level_of[node as usize] = level;
        if levels.len() <= level as usize {
            levels.resize(level as usize + 1, Vec::new());
        }
        levels[level as usize].push(node);
    }
    (levels, cyclic)
}

/// Convert wire gain to linear scale.
/// `gain` is stored as `(ratio * 100 - 100)` where 0 = unity.
/// Clamps to minimum 0.0 to prevent negative gain from zero-amplitude wires.
fn gain_linear(gain: i16) -> f32 {
    ((gain as f32 + 100.0) / 100.0).max(0.0)
}

/// Pre-index connections by destination node with precomputed linear gains.
fn index_connections_by_dest(graph: &AudioGraph, n: usize) -> Vec<Vec<(NodeId, f32)>> {
    let mut by_dest = vec![Vec::new(); n];
    for conn in &graph.connections {
        if (conn.to as usize) < n {
            by_dest[conn.to as usize].push((conn.from, gain_linear(conn.gain)));
        }
    }
    by_dest
}

/// Gather input buffers from all connections feeding into `node_id`.
/// Uses pre-indexed connections for O(inputs) instead of O(all_connections).
pub fn gather_inputs(
    conn_by_dest: &[Vec<(NodeId, f32)>],
    node_outputs: &[AudioBuffer],
    node_id: NodeId,
    scratch: &mut AudioBuffer,
) {
    scratch.silence();
    let inputs = match conn_by_dest.get(node_id as usize) {
        Some(v) => v,
        None => return,
    };
    for &(from, gain) in inputs {
        if let Some(src) = node_outputs.get(from as usize) {
            scratch.mix_from_scaled(src, gain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_ir::{AudioGraph, NodeType};

    fn conn_index(graph: &AudioGraph) -> Vec<Vec<(NodeId, f32)>> {
        index_connections_by_dest(graph, graph.nodes.len())
    }

    fn effect_node(name: &str) -> NodeType {
        NodeType::Machine { machine_name: alloc::string::String::from(name), is_tracker: false }
    }

    #[test]
    fn master_only_graph() {
        let graph = AudioGraph::with_master();
        let order = topological_sort(&graph);
        assert_eq!(order, vec![0]);
    }

    #[test]
    fn four_channels_to_master() {
        let mut graph = AudioGraph::with_master(); // node 0 = Master
        for i in 0..4u8 {
            let id = graph.add_node(effect_node(&alloc::format!("N{}", i)));
            graph.connect(id, 0);
        }
        let order = topological_sort(&graph);

        // All 4 channels must come before Master
        assert_eq!(order.len(), 5);
        let master_pos = order.iter().position(|&id| id == 0).unwrap();
        for &ch_id in &order[..master_pos] {
            assert_ne!(ch_id, 0);
        }
        assert_eq!(order[master_pos], 0);
    }

    #[test]
    fn chain_topology() {
        // A → B → Master
        let mut graph = AudioGraph::with_master(); // 0 = Master
        let a = graph.add_node(effect_node("A")); // 1
        let b = graph.add_node(effect_node("A")); // 2
        graph.connect(a, b);
        graph.connect(b, 0);

        let order = topological_sort(&graph);
        assert_eq!(order.len(), 3);

        let pos_a = order.iter().position(|&id| id == a).unwrap();
        let pos_b = order.iter().position(|&id| id == b).unwrap();
        let pos_m = order.iter().position(|&id| id == 0).unwrap();
        assert!(pos_a < pos_b);
        assert!(pos_b < pos_m);
    }

    #[test]
    fn gather_inputs_sums_sources() {
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let b = graph.add_node(effect_node("B"));
        graph.connect(a, 0);
        graph.connect(b, 0);

        let mut outputs: Vec<AudioBuffer> = (0..3).map(|_| AudioBuffer::new(2, 1)).collect();
        outputs[a as usize].channel_mut(0)[0] = 100.0 / 32768.0;
        outputs[a as usize].channel_mut(1)[0] = 50.0 / 32768.0;
        outputs[b as usize].channel_mut(0)[0] = 200.0 / 32768.0;
        outputs[b as usize].channel_mut(1)[0] = 150.0 / 32768.0;

        let mut scratch = AudioBuffer::new(2, 1);
        gather_inputs(&conn_index(&graph), &outputs, 0, &mut scratch);
        assert!((scratch.channel(0)[0] - 300.0 / 32768.0).abs() < 1e-6);
        assert!((scratch.channel(1)[0] - 200.0 / 32768.0).abs() < 1e-6);
    }

    #[test]
    fn gather_inputs_no_connections_returns_silence() {
        let graph = AudioGraph::with_master();
        let outputs = vec![AudioBuffer::new(2, 1)];
        let mut scratch = AudioBuffer::new(2, 1);
        gather_inputs(&conn_index(&graph), &outputs, 0, &mut scratch);
        assert_eq!(scratch.channel(0)[0], 0.0);
        assert_eq!(scratch.channel(1)[0], 0.0);
    }

    #[test]
    fn gather_inputs_with_gain() {
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        // Manually set gain to -50 (half volume)
        graph.connections.clear();
        graph.connections.push(mb_ir::Connection {
            from: a,
            to: 0,
            from_channel: 0,
            to_channel: 0,
            gain: -50,
        });

        let mut outputs: Vec<AudioBuffer> = (0..2).map(|_| AudioBuffer::new(2, 1)).collect();
        outputs[a as usize].channel_mut(0)[0] = 1.0;

        let mut scratch = AudioBuffer::new(2, 1);
        gather_inputs(&conn_index(&graph), &outputs, 0, &mut scratch);
        assert!((scratch.channel(0)[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn gain_linear_clamps_negative_to_zero() {
        // gain = -100 maps to 0.0 linear (silence)
        assert_eq!(gain_linear(-100), 0.0);
        // gain = -200 would be negative without clamp
        assert_eq!(gain_linear(-200), 0.0);
        // gain = i16::MIN should also clamp to 0.0
        assert_eq!(gain_linear(i16::MIN), 0.0);
    }

    #[test]
    fn gain_linear_unity_at_zero() {
        assert!((gain_linear(0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn gather_inputs_zero_gain_is_silent() {
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        graph.connections.clear();
        graph.connections.push(mb_ir::Connection {
            from: a, to: 0, from_channel: 0, to_channel: 0, gain: -100,
        });

        let mut outputs: Vec<AudioBuffer> = (0..2).map(|_| AudioBuffer::new(2, 1)).collect();
        outputs[a as usize].channel_mut(0)[0] = 1.0;

        let mut scratch = AudioBuffer::new(2, 1);
        gather_inputs(&conn_index(&graph), &outputs, 0, &mut scratch);
        assert_eq!(scratch.channel(0)[0], 0.0);
    }

    #[test]
    fn graph_state_from_graph() {
        let mut graph = AudioGraph::with_master();
        for i in 0..4u8 {
            let id = graph.add_node(effect_node(&alloc::format!("N{}", i)));
            graph.connect(id, 0);
        }
        let state = GraphState::from_graph(&graph);
        assert_eq!(state.node_outputs.len(), 5);
        assert_eq!(state.topo_order.len(), 5);
        assert_eq!(state.work.len(), 5);
        assert!(!state.cyclic);
    }

    // === Level partitioning (M1) ===

    fn levels(graph: &AudioGraph) -> Vec<Vec<NodeId>> {
        GraphState::from_graph(graph).topo_levels
    }

    #[test]
    fn levels_linear_chain() {
        // A → B → Master: one node per level, in chain order.
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let b = graph.add_node(effect_node("B"));
        graph.connect(a, b);
        graph.connect(b, 0);

        assert_eq!(levels(&graph), vec![vec![a], vec![b], vec![0]]);
    }

    #[test]
    fn levels_fan_out() {
        // A → {B, C, D} → Master: the three effects share one level.
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let mut middle = Vec::new();
        for name in ["B", "C", "D"] {
            let id = graph.add_node(effect_node(name));
            graph.connect(a, id);
            graph.connect(id, 0);
            middle.push(id);
        }

        let lv = levels(&graph);
        assert_eq!(lv.len(), 3);
        assert_eq!(lv[0], vec![a]);
        assert_eq!(lv[1].len(), 3);
        for id in &middle {
            assert!(lv[1].contains(id));
        }
        assert_eq!(lv[2], vec![0]);
        assert_eq!(GraphState::from_graph(&graph).max_level_width, 3);
    }

    #[test]
    fn levels_diamond() {
        // A → {B, C} → D → Master.
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let b = graph.add_node(effect_node("B"));
        let c = graph.add_node(effect_node("C"));
        let d = graph.add_node(effect_node("D"));
        graph.connect(a, b);
        graph.connect(a, c);
        graph.connect(b, d);
        graph.connect(c, d);
        graph.connect(d, 0);

        let lv = levels(&graph);
        assert_eq!(lv.len(), 4);
        assert_eq!(lv[0], vec![a]);
        assert_eq!(lv[1].len(), 2);
        assert!(lv[1].contains(&b) && lv[1].contains(&c));
        assert_eq!(lv[2], vec![d]);
        assert_eq!(lv[3], vec![0]);
    }

    #[test]
    fn levels_longest_path_wins() {
        // A → B → D and A → D: D sits one level below its deepest pred (B).
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let b = graph.add_node(effect_node("B"));
        let d = graph.add_node(effect_node("D"));
        graph.connect(a, b);
        graph.connect(a, d);
        graph.connect(b, d);
        graph.connect(d, 0);

        let lv = levels(&graph);
        assert_eq!(lv, vec![vec![a], vec![b], vec![d], vec![0]]);
    }

    #[test]
    fn levels_duplicate_edges() {
        // A → B connected twice: B is still level 1 exactly once.
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let b = graph.add_node(effect_node("B"));
        graph.connect(a, b);
        graph.connect(a, b);
        graph.connect(b, 0);

        assert_eq!(levels(&graph), vec![vec![a], vec![b], vec![0]]);
    }

    #[test]
    fn levels_orphan_node_joins_source_level() {
        // Unconnected node has in-degree 0 → level 0 alongside the chain source.
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let orphan = graph.add_node(effect_node("Orphan"));
        graph.connect(a, 0);

        let lv = levels(&graph);
        assert_eq!(lv.len(), 2);
        assert!(lv[0].contains(&a) && lv[0].contains(&orphan));
        assert_eq!(lv[1], vec![0]);
    }

    #[test]
    fn levels_master_only() {
        let graph = AudioGraph::with_master();
        assert_eq!(levels(&graph), vec![vec![0]]);
        assert!(!GraphState::from_graph(&graph).cyclic);
    }

    #[test]
    fn levels_cycle_marks_cyclic_and_excludes_residual() {
        // A → B → A cycle, Master unconnected: A and B are residual (never
        // rendered), Master alone is sortable. The cyclic flag keeps rendering
        // on the serial legacy path.
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        let b = graph.add_node(effect_node("B"));
        graph.connect(a, b);
        graph.connect(b, a);

        let state = GraphState::from_graph(&graph);
        assert!(state.cyclic);
        assert_eq!(state.topo_order, vec![0]);
        assert_eq!(state.topo_levels, vec![vec![0]]);
        assert!(!state.topo_levels.iter().flatten().any(|&n| n == a || n == b));
    }

    #[test]
    fn levels_self_loop_marks_cyclic() {
        let mut graph = AudioGraph::with_master();
        let a = graph.add_node(effect_node("A"));
        graph.connect(a, a);
        graph.connect(a, 0);

        let state = GraphState::from_graph(&graph);
        assert!(state.cyclic);
    }
}
