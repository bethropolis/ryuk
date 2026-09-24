// SPDX-License-Identifier: GPL-2.0
//
// ryuk scheduler events: wakeups and switch-ins for one target process.
//
// Two tracepoints, one filter, one ring buffer:
//
//   tp/sched/sched_wakeup  -> the target (or one of its threads) became runnable
//   tp/sched/sched_switch  -> one of the target's threads started running
//
// The `tids` map holds the target's thread ids, refreshed from userspace
// (`/proc/<pid>/task`). In-kernel filtering keeps whole-system event
// volume out of the ring buffer: ryuk measures its target, never the
// machine (AGENTS.md §3.1 — lower disturbance over better telemetry).
//
// Timestamps are `bpf_ktime_get_ns` (CLOCK_MONOTONIC), the same clock the
// collector stamps procfs observations with, so wakeup delays derive
// from one time base. Each submitted event carries a sequence number;
// the counter advances even when the ring buffer is full, so userspace
// detects drops as sequence gaps instead of silently undercounting.

#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>

// Event kinds, mirrored by the Rust decoder — never renumber without it.
#define RYUK_SCHED_WAKEUP 1
#define RYUK_SCHED_SWITCH_IN 2

// Stable tracepoint ABI (TRACE_EVENT definitions): the leading 8 bytes
// are `struct trace_entry` (type/flags/preempt/pid); the rest is the
// tracepoint's own payload, unchanged across kernels.
struct sched_wakeup_args {
	__u64 pad;
	char comm[16];
	__u32 pid;
	__u32 prio;
	__u32 success;
	__u32 target_cpu;
};

struct sched_switch_args {
	__u64 pad;
	char prev_comm[16];
	__u32 prev_pid;
	__u32 prev_prio;
	__u64 prev_state;
	char next_comm[16];
	__u32 next_pid;
	__u32 next_prio;
};

// One submitted observation. `#[repr(C)]` mirror on the Rust side.
struct ryuk_sched_event {
	__u64 seq;
	__u32 kind;
	__u32 tid;
	__u64 t_ns;
};

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, __u32);
	__type(value, __u8);
} tids SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 256 * 1024);
} events SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, __u32);
	__type(value, __u64);
} seq SEC(".maps");

static __always_inline void ryuk_submit(__u32 kind, __u32 tid)
{
	__u32 zero = 0;
	__u64 *seqp = bpf_map_lookup_elem(&seq, &zero);
	__u64 seq = 0;
	if (seqp) {
		// Advance first: on a full ring buffer the reservation
		// below fails, and the consumed number turns the drop into
		// a detectable sequence gap instead of a silent undercount.
		seq = __sync_fetch_and_add(seqp, 1);
	}
	struct ryuk_sched_event *e = bpf_ringbuf_reserve(&events, sizeof(*e), 0);
	if (!e)
		return;
	e->seq = seq;
	e->kind = kind;
	e->tid = tid;
	e->t_ns = bpf_ktime_get_ns();
	bpf_ringbuf_submit(e, 0);
}

SEC("tp/sched/sched_wakeup")
int handle_wakeup(void *ctx)
{
	struct sched_wakeup_args *args = ctx;
	__u32 tid = args->pid;
	// tid 0 is the swapper, never a target thread; the lookup
	// rejects it the same way it rejects every foreign thread.
	if (!bpf_map_lookup_elem(&tids, &tid))
		return 0;
	ryuk_submit(RYUK_SCHED_WAKEUP, tid);
	return 0;
}

SEC("tp/sched/sched_switch")
int handle_switch(void *ctx)
{
	struct sched_switch_args *args = ctx;
	__u32 tid = args->next_pid;
	if (!bpf_map_lookup_elem(&tids, &tid))
		return 0;
	ryuk_submit(RYUK_SCHED_SWITCH_IN, tid);
	return 0;
}

char LICENSE[] SEC("license") = "GPL";
