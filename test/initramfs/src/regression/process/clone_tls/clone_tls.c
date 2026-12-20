// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <asm/prctl.h>
#include <linux/sched.h>
#include <signal.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../../common/test.h"

/* The last page below the canonical boundary is outside the user range. */
#define USER_LIMIT ((1UL << 47) - 4096)
#define TID_SENTINEL (-123)

static int *child_tid;
static unsigned long inherited_fs;

/* The child has no libc TLS. Use only raw syscalls until it exits. */
static __attribute__((no_stack_protector)) long
clone_and_check_tls(long nr, struct clone_args *args, unsigned long expected_fs)
{
	register unsigned long r10 asm("r10") = args->child_tid;
	register unsigned long r8 asm("r8") = args->tls;
	long ret;

	if (nr == SYS_clone) {
		unsigned long parent = args->flags & CLONE_PIDFD ?
					       args->pidfd :
					       args->parent_tid;
		asm volatile("syscall"
			     : "=a"(ret)
			     : "a"(nr), "D"(args->flags | args->exit_signal),
			       "S"(0UL), "d"(parent), "r"(r10), "r"(r8)
			     : "rcx", "r11", "memory", "cc");
	} else {
		asm volatile("syscall"
			     : "=a"(ret)
			     : "a"(nr), "D"(args), "S"(sizeof(*args))
			     : "rcx", "r11", "memory", "cc");
	}

	if (ret == 0) {
		unsigned long actual_fs = 0;
		asm volatile("syscall"
			     : "=a"(ret)
			     : "a"(SYS_arch_prctl), "D"(ARCH_GET_FS),
			       "S"(&actual_fs)
			     : "rcx", "r11", "memory", "cc");
		asm volatile("syscall"
			     :
			     : "a"(SYS_exit),
			       "D"((long)(ret != 0 || actual_fs != expected_fs))
			     : "rcx", "r11", "memory", "cc");
		__builtin_unreachable();
	}

	if (ret < 0) {
		errno = -ret;
		return -1;
	}
	return ret;
}

FN_SETUP(shared_tid)
{
	/* Shared memory makes an erroneous child TID write visible to the parent. */
	child_tid = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
			 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	CHECK_WITH(child_tid, _ret != MAP_FAILED);
	CHECK(syscall(SYS_arch_prctl, ARCH_GET_FS, &inherited_fs));
}
END_SETUP()

FN_TEST(clone_tls)
{
	const unsigned long invalid[] = {
		USER_LIMIT,
		1UL << 63, /* Non-canonical with either four or five page-table levels. */
		0xffff800000000000UL,
	};
	const unsigned long valid[] = { 0, (unsigned long)child_tid,
					USER_LIMIT - 1 };
	const long calls[] = { SYS_clone, SYS_clone3 };

	for (size_t call = 0; call < sizeof(calls) / sizeof(calls[0]); call++) {
		long nr = calls[call];
		if (nr == SYS_clone3 && syscall(nr, NULL, 0) == -1 &&
		    errno == ENOSYS) {
			fprintf(stderr, "clone3 unavailable: skipped\n");
			continue;
		}

		for (size_t i = 0; i < sizeof(invalid) / sizeof(invalid[0]);
		     i++) {
			for (int use_pidfd = 0; use_pidfd < 2; use_pidfd++) {
				int parent_tid = TID_SENTINEL;
				int pidfd = TID_SENTINEL;
				*child_tid = TID_SENTINEL;
				struct clone_args args = {
					.flags = CLONE_SETTLS |
						 CLONE_CHILD_SETTID |
						 (use_pidfd ?
							  CLONE_PIDFD :
							  CLONE_PARENT_SETTID),
					.parent_tid = (uintptr_t)&parent_tid,
					.child_tid = (uintptr_t)child_tid,
					.pidfd = (uintptr_t)&pidfd,
					.exit_signal = SIGCHLD,
					.tls = invalid[i],
				};
				long pid = TEST(clone_and_check_tls(nr, &args,
								    args.tls),
						EPERM, _ret == -1);
				/* Reap an unexpected child before inspecting its writes. */
				if (pid > 0)
					CHECK(waitpid(pid, NULL, 0));
				TEST_RES(parent_tid, _ret == TID_SENTINEL);
				TEST_RES(*child_tid, _ret == TID_SENTINEL);
				TEST_RES(pidfd, _ret == TID_SENTINEL);
				if (pidfd >= 0)
					CHECK(close(pidfd));
				TEST(waitpid(-1, NULL, WNOHANG), ECHILD,
				     _ret == -1);
			}
		}

		/* Invalid flag combinations precede TLS; bad TID/pidfd pointers do not. */
		struct clone_args args = {
			.flags = CLONE_SETTLS | CLONE_SIGHAND,
			.exit_signal = SIGCHLD,
			.tls = invalid[1],
		};
		TEST(clone_and_check_tls(nr, &args, 0), EINVAL, _ret == -1);
		args.flags = CLONE_SETTLS | CLONE_PARENT_SETTID;
		TEST(clone_and_check_tls(nr, &args, 0), EPERM, _ret == -1);
		args.flags = CLONE_SETTLS | CLONE_PIDFD;
		TEST(clone_and_check_tls(nr, &args, 0), EPERM, _ret == -1);

		for (size_t i = 0; i < sizeof(valid) / sizeof(valid[0]); i++) {
			int parent_tid = TID_SENTINEL;
			*child_tid = TID_SENTINEL;
			args.flags = CLONE_SETTLS | CLONE_PARENT_SETTID |
				     CLONE_CHILD_SETTID;
			args.parent_tid = (uintptr_t)&parent_tid;
			args.child_tid = (uintptr_t)child_tid;
			args.tls = valid[i];
			long pid = TEST_RES(clone_and_check_tls(nr, &args,
								args.tls),
					    _ret > 0);
			if (pid > 0) {
				int status;
				TEST_RES(waitpid(pid, &status, 0),
					 _ret == pid && WIFEXITED(status) &&
						 WEXITSTATUS(status) == 0);
				TEST_RES(parent_tid, _ret == pid);
				TEST_RES(*child_tid, _ret == pid);
			}
		}

		/* Without CLONE_SETTLS, the TLS argument must be ignored. */
		args.flags = 0;
		args.tls = invalid[1];
		long pid = TEST_RES(
			clone_and_check_tls(nr, &args, inherited_fs), _ret > 0);
		if (pid > 0) {
			int status;
			TEST_RES(waitpid(pid, &status, 0),
				 _ret == pid && WIFEXITED(status) &&
					 WEXITSTATUS(status) == 0);
		}
		TEST(waitpid(-1, NULL, WNOHANG), ECHILD, _ret == -1);
	}
	CHECK(munmap(child_tid, 4096));
}
END_TEST()
