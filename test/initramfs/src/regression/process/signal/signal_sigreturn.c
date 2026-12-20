// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <signal.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>

#include "../../common/test.h"

static void set_noncanonical_rip(int sig, siginfo_t *info, void *context)
{
	ucontext_t *uc = context;

	uc->uc_mcontext.gregs[REG_RIP] = (greg_t)(1ULL << 63);
}

static void return_to_noncanonical_rip(void)
{
	struct sigaction action = { .sa_sigaction = set_noncanonical_rip,
				    .sa_flags = SA_SIGINFO };

	CHECK(sigemptyset(&action.sa_mask));
	CHECK(sigaction(SIGUSR1, &action, NULL));
	CHECK(raise(SIGUSR1));
	_exit(EXIT_FAILURE);
}

FN_TEST(sigreturn_noncanonical_rip_kills_child)
{
	pid_t pid = TEST_SUCC(fork());
	int status;

	if (pid == 0) {
		CHECK_WITH(signal(SIGSEGV, SIG_DFL), _ret != SIG_ERR);
		return_to_noncanonical_rip();
	}

	TEST_RES(waitpid(pid, &status, 0), _ret == pid && WIFSIGNALED(status) &&
						   WTERMSIG(status) == SIGSEGV);
}
END_TEST()

static void catch_segv(int sig)
{
	_exit(sig == SIGSEGV ? EXIT_SUCCESS : EXIT_FAILURE);
}

FN_TEST(sigreturn_noncanonical_rip_is_catchable)
{
	pid_t pid = TEST_SUCC(fork());
	int status;

	if (pid == 0) {
		CHECK_WITH(signal(SIGSEGV, catch_segv), _ret != SIG_ERR);
		return_to_noncanonical_rip();
	}

	TEST_RES(waitpid(pid, &status, 0),
		 _ret == pid && WIFEXITED(status) &&
			 WEXITSTATUS(status) == EXIT_SUCCESS);
}
END_TEST()
