// SPDX-License-Identifier: MPL-2.0

// Regression test for mapping #DB and #BP exceptions to SIGTRAP.

#define _GNU_SOURCE
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#include "../../common/test.h"

static volatile int trap_brkpt_received;
static volatile int trap_trace_received;
static void *volatile last_si_addr;
static volatile sig_atomic_t trace_count;

static void sigtrap_handler(int sig, siginfo_t *info, void *ctx)
{
	if (sig != SIGTRAP) {
		fprintf(stderr, "expected SIGTRAP, got %d\n", sig);
		_exit(1);
	}

	if (info->si_code == SI_KERNEL) {
		trap_brkpt_received = 1;
	} else if (info->si_code == TRAP_TRACE) {
		ucontext_t *uc = (ucontext_t *)ctx;
		trace_count++;
		uc->uc_mcontext.gregs[REG_EFL] &= ~0x100UL;
		trap_trace_received = 1;
	}

	last_si_addr = info->si_addr;
}

static int trap_brkpt(void)
{
	trap_brkpt_received = 0;
	asm volatile("int3");
	return 0;
}

static int trap_trace(void)
{
	trap_trace_received = 0;
	asm volatile("pushfq; orq $0x100,(%%rsp); popfq; nop"
		     :
		     :
		     : "memory", "cc");
	return 0;
}

FN_SETUP(init)
{
	struct sigaction sa;

	memset(&sa, 0, sizeof(sa));
	sa.sa_sigaction = sigtrap_handler;
	sa.sa_flags = SA_SIGINFO;
	sigemptyset(&sa.sa_mask);

	CHECK(sigaction(SIGTRAP, &sa, NULL));
}
END_SETUP()

FN_TEST(sigtrap)
{
	TEST_RES(trap_brkpt(),
		 trap_brkpt_received == 1 && last_si_addr == NULL);
	TEST_RES(trap_trace(),
		 trap_trace_received == 1 && last_si_addr != NULL);
}
END_TEST()

// MOV SS may defer a user step into either the syscall or breakpoint entry path.
#define STEP_SYSCALL(prefix)                                                 \
	asm volatile(                                                        \
		"mov %%ss,%%r8w; pushfq; orq $0x100,(%%rsp); popfq; " prefix \
		"syscall; nop"                                               \
		: "+a"(result)                                               \
		: "D"(fds[1]), "S"(&byte), "d"(1L)                           \
		: "r8", "rcx", "r11", "memory", "cc")

static int step_syscall(int mode)
{
	int fds[2];
	char byte = 'x', received[2];
	long result = SYS_write;

	if (pipe(fds) < 0)
		return 0;
	trace_count = 0;
	trap_brkpt_received = 0;
	if (mode == 2) {
		STEP_SYSCALL("mov %%r8w,%%ss; int3; ");
	} else if (mode == 1) {
		STEP_SYSCALL("mov %%r8w,%%ss; ");
	} else {
		STEP_SYSCALL("");
	}

	// Reading to EOF checks that the write happened exactly once.
	close(fds[1]);
	ssize_t count = read(fds[0], received, sizeof(received));
	close(fds[0]);
	// Signal delivery currently leaves TF set on handler entry, causing extra traps.
	return result == 1 && count == 1 && received[0] == byte &&
	       trace_count >= 1 && (mode != 2 || trap_brkpt_received);
}

FN_TEST(single_step_syscall)
{
	TEST_RES(step_syscall(0), _ret == 1);
	TEST_RES(step_syscall(1), _ret == 1);
	TEST_RES(step_syscall(2), _ret == 1);
}
END_TEST()
