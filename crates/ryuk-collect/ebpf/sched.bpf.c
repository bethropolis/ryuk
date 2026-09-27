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
#include <stddef.h>

// Event kinds, mirrored by the Rust decoder — never renumber without it.
#define RYUK_SCHED_WAKEUP 1
#define RYUK_SCHED_SWITCH_IN 2

// Entries in the `tids` filter. Kept in step with the Rust-side constant
// that reports coverage against it; the static assert below fails the build
// if the two drift apart.
#define RYUK_TID_MAP_CAPACITY 4096
_Static_assert(RYUK_TID_MAP_CAPACITY == RYUK_TID_MAP_CAPACITY_RUST,
	       "C and Rust tid-map capacities must agree");

// ---------------------------------------------------------------------------
// Tracepoint ABI
//
// A tracepoint program's context pointer is the raw trace buffer, not a
// struct the kernel hands over. Its layout is the trace-event definition
// plus an 8-byte `struct trace_entry` header:
//
//   include/linux/trace_events.h
//     unsigned short type;         offset 0
//     unsigned char  flags;        offset 2
//     unsigned char  preempt_count; offset 3
//     int            pid;          offset 4   -> 8 bytes total
//
// The payload then follows at offset 8 with natural alignment, in
// `TP_STRUCT__entry` declaration order. Field *types* are as the kernel
// writes them — `pid_t` and `int` are signed — so they are declared signed
// here. Reading a signed field through an unsigned lvalue would be correct
// only by accident, and a negative pid can never be a target thread.
//
// Verified against this kernel (7.2.5) `include/trace/events/sched.h`:
//
//   sched_wakeup comes from DECLARE_EVENT_CLASS(sched_wakeup_template)
//   (sched.h:141-164):
//     __array(char, comm, TASK_COMM_LEN)  offset  8, 16 bytes
//     __field(pid_t, pid)                  offset 24,  4 bytes
//     __field(int, prio)                   offset 28,  4 bytes
//     __field(int, target_cpu)             offset 32,  4 bytes  (size 36)
//
//   NOTE there is no `success` field on this kernel. Older trace-event
//   shapes had one, and a struct carrying it puts `target_cpu` at offset 36
//   — which reads the wrong bytes here. That mismatch sat unread for a
//   while, which is exactly the failure mode `_Static_assert` below
//   prevents: a verifier-approved program reads whatever the struct says.
//
//   sched_switch (sched.h:220-237):
//     __array(char, prev_comm, TASK_COMM_LEN) offset  8, 16 bytes
//     __field(pid_t, prev_pid)                 offset 24,  4 bytes
//     __field(int, prev_prio)                  offset 28,  4 bytes
//     __field(long, prev_state)                offset 32,  8 bytes
//     __array(char, next_comm, TASK_COMM_LEN) offset 40, 16 bytes
//     __field(pid_t, next_pid)                 offset 56,  4 bytes
//     __field(int, next_prio)                  offset 60,  4 bytes (size 64)
//
// Only `pid` and `next_pid` are read. Both are asserted below, so a kernel
// whose layout differs fails the build here instead of at runtime. The
// trailing fields are declared to document the layout, not because they are
// used; dropping them would make a future reader unable to tell where the
// next field would land.
struct sched_wakeup_args {
	__u64 trace_entry; // opaque 8-byte common header
	char comm[16];     // offset 8
	int pid;           // offset 24
	int prio;          // offset 28
	int target_cpu;    // offset 32
};

struct sched_switch_args {
	__u64 trace_entry; // opaque 8-byte common header
	char prev_comm[16]; // offset  8
	int prev_pid;       // offset 24
	int prev_prio;      // offset 28
	long prev_state;    // offset 32
	char next_comm[16]; // offset 40
	int next_pid;       // offset 56
	int next_prio;      // offset 60
};

// The offsets the two programs actually read. If a kernel's trace-event
// definition changes shape, this is where the build stops.
//
// The payload-end assertions are `offsetof + sizeof` rather than `sizeof` of
// the whole struct: the `__u64` header member aligns the struct to 8, so
// `sizeof` includes trailing padding the kernel's own `__entry` also carries.
// What must match is where the last declared field ends, which is what a
// field's offset is derived from.
_Static_assert(offsetof(struct sched_wakeup_args, pid) == 24,
	       "sched_wakeup pid moved; re-derive from include/trace/events/sched.h");
_Static_assert(offsetof(struct sched_wakeup_args, target_cpu) + sizeof(int) == 36,
	       "sched_wakeup payload changed size; the declared layout is stale");
_Static_assert(offsetof(struct sched_switch_args, next_pid) == 56,
	       "sched_switch next_pid moved; re-derive from include/trace/events/sched.h");
_Static_assert(offsetof(struct sched_switch_args, next_prio) + sizeof(int) == 64,
	       "sched_switch payload changed size; the declared layout is stale");

// One submitted observation. `#[repr(C)]` mirror on the Rust side
// (`SCHED_EVENT_LEN`), whose tests pin the same 24 bytes byte-for-byte.
struct ryuk_sched_event {
	__u64 seq;
	__u32 kind;
	__u32 tid;
	__u64 t_ns;
};

_Static_assert(sizeof(struct ryuk_sched_event) == 24,
	       "ryuk_sched_event must stay 24 bytes to match SCHED_EVENT_LEN");
_Static_assert(offsetof(struct ryuk_sched_event, t_ns) == 16,
	       "ryuk_sched_event t_ns offset must match the Rust decoder");

// The target's thread ids, refreshed from userspace. Keyed by numeric tid
// only: a tracepoint exposes a pid and nothing else, so this cannot
// distinguish a recycled tid from the thread it replaced. That window is
// documented in `ryuk_collect::ebpf` rather than papered over here.
//
// Capacity: 4096. A HASH map costs roughly sizeof(struct bpf_map) plus a
// per-entry key/value/hash slot, so 4096 x (4 + 1) bytes of payload lands
// well under a megabyte of kernel memory charged at creation — cheap
// against the cost of silently not recording a thread-heavy target.
//
// Capacity is *not* the correctness story. A target with more threads than
// this has incomplete coverage, and the userspace side reports that
// (`SchedulerCoverage`) rather than presenting a partial filter as whole.
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, RYUK_TID_MAP_CAPACITY);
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
	// pid 0 is the idle task, which is never a target thread; the map
	// lookup rejects it anyway, but the guard makes the reason explicit
	// and keeps a negative value from being cast into a huge tid.
	if (args->pid <= 0)
		return 0;
	__u32 tid = (__u32)args->pid;
	if (!bpf_map_lookup_elem(&tids, &tid))
		return 0;
	ryuk_submit(RYUK_SCHED_WAKEUP, tid);
	return 0;
}

SEC("tp/sched/sched_switch")
int handle_switch(void *ctx)
{
	struct sched_switch_args *args = ctx;
	if (args->next_pid <= 0)
		return 0;
	__u32 tid = (__u32)args->next_pid;
	if (!bpf_map_lookup_elem(&tids, &tid))
		return 0;
	ryuk_submit(RYUK_SCHED_SWITCH_IN, tid);
	return 0;
}

char LICENSE[] SEC("license") = "GPL";
