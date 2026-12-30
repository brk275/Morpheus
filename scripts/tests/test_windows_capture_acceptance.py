import contextlib
import ctypes
import io
import json
from pathlib import Path
import subprocess
import struct
import sys
import tempfile
import tarfile
import types
import unittest
from unittest.mock import Mock, patch

from scripts import run_windows_capture_acceptance as capture
from scripts import windows_update_acceptance as update


HOSTED = {"MORPHEUS_WINDOWS_CAPTURE_ACCEPTANCE": "1", "GITHUB_ACTIONS": "true",
          "RUNNER_ENVIRONMENT": "github-hosted", "RUNNER_OS": "Windows"}


class Startup(ctypes.Structure):
    _fields_ = [(name, ctypes.c_size_t) for name in ("cb", "flags", "stdin", "stdout", "stderr")]


class Process(ctypes.Structure):
    _fields_ = [(name, ctypes.c_size_t) for name in ("process", "thread", "pid", "tid")]


class Kernel:
    """Portable Win32-call contract fake; never creates a process or a window."""
    def __init__(self, *, assign=True, resume=1, create=True, duplicate_failure=None):
        self.assign, self.resume, self.create = assign, resume, create
        self.duplicate_failure = duplicate_failure
        self.calls, self.terminated = [], set()
        self.duplicates = 0
        self.sources = []
        self.directories = []

    def GetCurrentProcess(self):
        return -1

    def DuplicateHandle(self, current, source, destination, result, access, inherit, options):
        self.duplicates += 1
        self.sources.append(source)
        self.calls.append(("duplicate", inherit, options))
        if self.duplicate_failure == self.duplicates:
            return False
        result._obj.value = 100 + self.duplicates
        return True

    def CreateProcessW(self, executable, command, security, thread_security, inherit, flags,
                       environment, directory, startup, process):
        self.directories.append(directory)
        self.calls.append(("create", executable, command.value, inherit, flags,
                           environment[len(environment)-2:], startup._obj.stdin,
                           startup._obj.stdout, startup._obj.stderr))
        if self.create:
            process._obj.process, process._obj.thread = 20, 21
        return self.create

    def AssignProcessToJobObject(self, job, process):
        self.calls.append(("assign", job, process))
        return self.assign

    def ResumeThread(self, thread):
        self.calls.append(("resume", thread))
        return self.resume

    def WaitForSingleObject(self, handle, milliseconds):
        self.calls.append(("wait", handle, milliseconds))
        return 0 if handle in self.terminated else 258

    def TerminateProcess(self, handle, code):
        self.calls.append(("terminate", handle))
        self.terminated.add(handle)
        return True

    def TerminateJobObject(self, job, code):
        self.calls.append(("terminate_job", job))
        return True

    def CloseHandle(self, handle):
        self.calls.append(("close", handle))
        return True


def job_with(kernel):
    job = capture.WindowsJob.__new__(capture.WindowsJob)
    job.kernel, job.Startup, job.Process = kernel, Startup, Process
    job.job, job.handles = 10, []
    job.active = Mock(return_value=0)
    return job


class WindowsCaptureTests(unittest.TestCase):
    def test_guard_requires_explicit_hosted_windows(self):
        capture.guard(HOSTED, "win32")
        for key in HOSTED:
            environment = HOSTED.copy()
            environment.pop(key)
            with self.subTest(key=key), self.assertRaises(capture.Failure):
                capture.guard(environment, "win32")
        for platform in ("linux", "darwin"):
            with self.assertRaises(capture.Failure):
                capture.guard(HOSTED, platform)
        with self.assertRaises(capture.Failure):
            capture.guard(dict(HOSTED, RUNNER_ENVIRONMENT="self-hosted"), "win32")

    def test_pass_requires_exact_named_nonempty_test_result(self):
        line = f"test {capture.TARGET} ... ok\n"
        summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2s\n"
        self.assertTrue(capture.passed(line + summary))
        for invalid in (line, summary, line + summary.replace("1 passed", "0 passed"),
                        line.replace(capture.TARGET, "different_test") + summary,
                        line + summary.replace("0 ignored", "1 ignored"),
                        line + summary.replace("0 failed", "1 failed")):
            self.assertFalse(capture.passed(invalid))

    def test_stage_and_failure_values_are_bounded(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stage"
            self.assertEqual(capture.stage_fact(path), "unavailable")
            for value in capture.STAGES:
                path.write_text(value)
                self.assertEqual(capture.stage_fact(path), value)
            for value in ("private/path", "complete\nprivate", "x" * 200):
                path.write_text(value)
                self.assertEqual(capture.stage_fact(path), "unknown")
        self.assertEqual(capture.Failure("private/error").code, "internal")
        for status in (-1, True, "private/error", 1 << 32):
            self.assertIsNone(capture.Failure("capture", status).status)
        self.assertEqual(capture.Failure("capture", 0xC0000005).status, 0xC0000005)

    def test_executable_requires_one_actual_test_artifact(self):
        with tempfile.TemporaryDirectory() as directory:
            executable = Path(directory) / "windows_capture-fixture.exe"
            executable.touch()
            artifact = {"reason": "compiler-artifact", "target": {"name": "windows_capture", "kind": ["test"]},
                        "profile": {"test": True}, "executable": str(executable)}
            output = json.dumps(artifact)
            self.assertEqual(capture.executable_from_output(output), executable.resolve())
            for invalid in (output + "\n" + output, "{}", "null", "unstructured compiler error",
                            json.dumps(dict(artifact, target=None)), json.dumps(dict(artifact, profile=[])),
                            json.dumps(dict(artifact, executable="relative.exe"))):
                with self.subTest(invalid=invalid), self.assertRaises(capture.Failure):
                    capture.executable_from_output(invalid)

    def invoke_spawn(self, kernel):
        job = job_with(kernel)
        with tempfile.TemporaryFile() as log, patch.dict(sys.modules, {"msvcrt": types.SimpleNamespace(get_osfhandle=lambda fd: fd)}), \
                patch.object(ctypes, "get_last_error", return_value=5, create=True):
            command = [str(Path("folder with spaces/tool.exe").resolve()), 'quoted"argument', "two words", ""]
            result = job.spawn(command, {"FIXTURE": "value"}, log)
        return job, command, result

    def test_child_is_suspended_then_assigned_before_resume(self):
        kernel = Kernel()
        job, command, result = self.invoke_spawn(kernel)
        self.assertEqual(result, 20)
        self.assertEqual(job.handles, [20])
        creation = next(call for call in kernel.calls if call[0] == "create")
        self.assertEqual(creation[1:3], (command[0], subprocess.list2cmdline(command)))
        self.assertTrue(creation[4] & 4)  # CREATE_SUSPENDED
        self.assertTrue(creation[4] & 0x400)  # CREATE_UNICODE_ENVIRONMENT
        self.assertEqual(creation[5], "\0\0")
        self.assertEqual(creation[6:], (101, 102, 102))
        events = [call[0] for call in kernel.calls]
        self.assertLess(events.index("assign"), events.index("resume"))
        self.assertIn(("close", 21), kernel.calls)
        self.assertIn(("close", 101), kernel.calls)
        self.assertIn(("close", 102), kernel.calls)
        self.assertNotIn(("close", 20), kernel.calls)

    def test_explicit_export_cwd_keeps_suspended_job_ownership_and_refuses_injection(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            kernel = Kernel()
            job = job_with(kernel)
            with tempfile.TemporaryFile() as log, \
                    patch.dict(sys.modules, {"msvcrt": types.SimpleNamespace(get_osfhandle=lambda fd: fd)}), \
                    patch.object(ctypes, "get_last_error", return_value=5, create=True):
                job.spawn([str(root / "fixture.exe")], {"FIXTURE": "value"}, log, cwd=root)
                self.assertEqual(kernel.directories, [str(root)])
                events = [call[0] for call in kernel.calls]
                self.assertLess(events.index("assign"), events.index("resume"))
                for cwd, environment in (("C:relative", {}), ("relative", {}), (str(root) + "\0", {}),
                                         (root, {"BAD=KEY": "value"}), (root, {"BAD": "injected\0value"})):
                    before = len(kernel.calls)
                    with self.subTest(cwd=cwd), self.assertRaises(capture.Failure):
                        job.spawn([str(root / "fixture.exe")], environment, log, cwd=cwd)
                    self.assertEqual(len(kernel.calls), before)

    def test_private_stdin_is_duplicated_without_closing_the_callers_stream(self):
        kernel = Kernel()
        job = job_with(kernel)
        with tempfile.TemporaryFile() as source, tempfile.TemporaryFile() as log, \
                patch.dict(sys.modules, {"msvcrt": types.SimpleNamespace(get_osfhandle=lambda fd: fd)}), \
                patch.object(ctypes, "get_last_error", return_value=5, create=True), \
                patch("builtins.open", side_effect=AssertionError("provided stdin must not open devnull")):
            result = job.spawn([str(Path("fixture.exe").resolve())], {}, log, stdin_stream=source)
            self.assertEqual(result, 20)
            self.assertEqual(kernel.sources, [source.fileno(), log.fileno()])
            self.assertFalse(source.closed)
            self.assertFalse(log.closed)
        events = [call[0] for call in kernel.calls]
        self.assertLess(events.index("assign"), events.index("resume"))
        self.assertEqual([call for call in kernel.calls if call[0] == "close"],
                         [("close", 21), ("close", 101), ("close", 102)])

    def test_separate_raw_stdout_and_stderr_keep_suspended_job_and_owned_duplicates(self):
        for failure in (None, 3):
            kernel = Kernel(duplicate_failure=failure)
            job = job_with(kernel)
            with tempfile.TemporaryFile() as source, tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err, \
                    patch.dict(sys.modules, {"msvcrt": types.SimpleNamespace(get_osfhandle=lambda fd: fd)}), \
                    patch.object(ctypes, "get_last_error", return_value=5, create=True):
                if failure:
                    with self.assertRaises(capture.Failure):
                        job.spawn([str(Path("fixture.exe").resolve())], {}, out, stdin_stream=source, stderr_stream=err)
                    self.assertNotIn("create", [entry[0] for entry in kernel.calls])
                else:
                    job.spawn([str(Path("fixture.exe").resolve())], {}, out, stdin_stream=source, stderr_stream=err)
                    creation = next(entry for entry in kernel.calls if entry[0] == "create")
                    self.assertEqual(creation[6:], (101, 102, 103))
                    events = [entry[0] for entry in kernel.calls]
                    self.assertLess(events.index("assign"), events.index("resume"))
                self.assertEqual(kernel.sources, [source.fileno(), out.fileno(), err.fileno()])
                self.assertFalse(source.closed or out.closed or err.closed)
                closed = [entry[1] for entry in kernel.calls if entry[0] == "close"]
                self.assertIn(101, closed); self.assertIn(102, closed)
                if not failure: self.assertIn(103, closed)

    def test_private_stdin_failure_paths_close_only_owned_duplicates(self):
        for options in ({"duplicate_failure": 1}, {"duplicate_failure": 2},
                        {"create": False}, {"assign": False}, {"resume": 0}):
            with self.subTest(options=options):
                kernel = Kernel(**options)
                job = job_with(kernel)
                with tempfile.TemporaryFile() as source, tempfile.TemporaryFile() as log, \
                        patch.dict(sys.modules, {"msvcrt": types.SimpleNamespace(get_osfhandle=lambda fd: fd)}), \
                        patch.object(ctypes, "get_last_error", return_value=5, create=True):
                    with self.assertRaises(capture.Failure):
                        job.spawn([str(Path("fixture.exe").resolve())], {}, log, stdin_stream=source)
                    self.assertFalse(source.closed)
                    self.assertFalse(log.closed)
                    expected = [] if options.get("duplicate_failure") == 1 else [101]
                    if options.get("duplicate_failure") is None:
                        expected.append(102)
                    closed = [call[1] for call in kernel.calls if call[0] == "close" and call[1] in (101, 102)]
                    self.assertEqual(closed, expected)
                if options.get("assign") is False or "resume" in options:
                    self.assertIn(("terminate", 20), kernel.calls)

    def test_assignment_failure_kills_suspended_child_and_never_resumes(self):
        kernel = Kernel(assign=False)
        with self.assertRaises(capture.Failure) as raised:
            self.invoke_spawn(kernel)
        self.assertEqual(raised.exception.code, "job_assignment")
        self.assertNotIn("resume", [call[0] for call in kernel.calls])
        self.assertIn(("terminate", 20), kernel.calls)
        self.assertLess(kernel.calls.index(("terminate", 20)), kernel.calls.index(("close", 21)))
        self.assertIn(("wait", 20, 10000), kernel.calls)

    def test_resume_failure_terminates_retained_child(self):
        for resume in (0, 2, 0xFFFFFFFF):
            kernel = Kernel(resume=resume)
            with self.subTest(resume=resume), self.assertRaises(capture.Failure) as raised:
                self.invoke_spawn(kernel)
            self.assertEqual(raised.exception.code, "process_start")
            self.assertIn(("terminate", 20), kernel.calls)

    def test_creation_and_duplication_failure_close_owned_handles(self):
        kernel = Kernel(create=False)
        with self.assertRaises(capture.Failure):
            self.invoke_spawn(kernel)
        self.assertEqual([call for call in kernel.calls if call[0] == "close"], [("close", 101), ("close", 102)])
        self.assertNotIn("assign", [call[0] for call in kernel.calls])
        kernel = Kernel(duplicate_failure=2)
        with self.assertRaises(capture.Failure):
            self.invoke_spawn(kernel)
        self.assertEqual([call for call in kernel.calls if call[0] == "close"], [("close", 101)])
        self.assertNotIn("create", [call[0] for call in kernel.calls])

    def test_cleanup_attempts_every_handle_even_after_failure(self):
        kernel = Kernel()
        job = job_with(kernel)
        job.handles = [20, 30]
        job.terminate_handle = Mock(side_effect=[capture.Failure("cleanup"), None])
        with self.assertRaises(capture.Failure):
            job.close()
        self.assertEqual([call.args[0] for call in job.terminate_handle.call_args_list], [20, 30])
        self.assertEqual([call for call in kernel.calls if call[0] == "close"], [("close", 20), ("close", 30), ("close", 10)])
        self.assertIsNone(job.job)
        self.assertEqual(job.handles, [])

    def test_failed_terminate_waits_for_delayed_completion_on_retained_handle(self):
        kernel = Kernel()
        kernel.WaitForSingleObject = Mock(side_effect=[258, 0])
        kernel.TerminateProcess = Mock(return_value=False)
        job = job_with(kernel)
        with patch.object(ctypes, "get_last_error", return_value=5, create=True):
            job.terminate_handle(20)
        self.assertEqual(kernel.WaitForSingleObject.call_args_list,
                         [unittest.mock.call(20, 0), unittest.mock.call(20, 10000)])
        kernel.TerminateProcess.assert_called_once_with(20, 1)

    def test_failed_terminate_timeout_or_wait_failure_never_passes(self):
        for wait_result in (258, 0xFFFFFFFF, 128):
            kernel = Kernel()
            kernel.WaitForSingleObject = Mock(side_effect=[258, wait_result])
            kernel.TerminateProcess = Mock(return_value=False)
            job = job_with(kernel)
            with (patch.object(ctypes, "get_last_error", side_effect=[5, 6], create=True),
                  self.subTest(wait_result=wait_result), self.assertRaises(capture.Failure) as raised):
                job.terminate_handle(20)
            facts = capture.failure_chain(raised.exception)
            self.assertEqual(facts[0], {"failure": "cleanup", "status": 5, "operation": "process_terminate"})
            self.assertEqual(facts[1]["operation"], "process_completion")
            self.assertEqual(facts[1].get("status"), 6 if wait_result == 0xFFFFFFFF else None)
            self.assertEqual(kernel.WaitForSingleObject.call_args.args, (20, 10000))

    def test_assignment_failure_is_retained_when_child_cleanup_also_fails(self):
        kernel = Kernel(assign=False)
        job = job_with(kernel)
        job.terminate_handle = Mock(side_effect=capture.Failure("cleanup", 5, "process_terminate"))
        with (patch.object(ctypes, "get_last_error", return_value=5, create=True),
              self.assertRaises(capture.Failure) as raised):
            job.assign_and_resume(20, 21)
        self.assertEqual(capture.failure_chain(raised.exception), [
            {"failure": "cleanup", "status": 5, "operation": "process_terminate"},
            {"failure": "job_assignment", "status": 5, "operation": "job_assign"},
        ])
        self.assertNotIn("resume", [call[0] for call in kernel.calls])

    def test_job_cleanup_preserves_each_distinct_operation_and_closes_all_handles(self):
        kernel = Kernel()
        kernel.TerminateJobObject = Mock(return_value=False)
        job = job_with(kernel)
        job.handles = [20, 30]
        job.terminate_handle = Mock(side_effect=[capture.Failure("cleanup", 5, "process_terminate"),
                                                capture.Failure("cleanup", 6, "process_completion")])
        with (patch.object(ctypes, "get_last_error", return_value=5, create=True),
              self.assertRaises(capture.Failure) as raised):
            job.close()
        self.assertEqual([item["operation"] for item in capture.failure_chain(raised.exception)],
                         ["job_terminate", "process_terminate", "process_completion"])
        self.assertEqual([call.args[0] for call in job.terminate_handle.call_args_list], [20, 30])
        self.assertEqual([call for call in kernel.calls if call[0] == "close"], [("close", 20), ("close", 30), ("close", 10)])

    def test_timeout_is_fixed_and_owner_always_closes(self):
        kernel = Kernel()
        job = job_with(kernel)
        with self.assertRaises(capture.Failure) as raised:
            job.wait(20, 2)
        self.assertEqual(raised.exception.code, "deadline")
        job.handles.append(20)
        job.close()
        self.assertIn(("terminate", 20), kernel.calls)

    def test_public_failure_withholds_raw_logs_and_paths(self):
        def fail(root, environment):
            (root / "stage").write_text("window_frames")
            (root / "test.log").write_text("PRIVATE-DESKTOP-PATH-AND-PANIC")
            raise capture.Failure("capture", 0xC0000005)
        output = io.StringIO()
        with patch.object(capture, "guard"), patch.object(capture, "execute", side_effect=fail), contextlib.redirect_stdout(output):
            self.assertEqual(capture.main(), 1)
        facts = json.loads(output.getvalue().split(": ", 1)[1])
        self.assertEqual(facts, {"passed": False, "stage": "window_frames", "failure": "capture", "status": 0xC0000005,
                                 "diagnostics": {"test_log": "complete", "named_test_failed": False,
                                                 "panic_reason": "none", "fixture_stage": "unavailable",
                                                 "fixture_exit_code": None}})
        self.assertNotIn("PRIVATE", output.getvalue())

    def test_unexpected_errors_are_static_and_not_passed(self):
        output = io.StringIO()
        with patch.object(capture, "guard"), patch.object(capture, "execute", side_effect=RuntimeError("PRIVATE")), contextlib.redirect_stdout(output):
            self.assertEqual(capture.main(), 1)
        self.assertNotIn("PRIVATE", output.getvalue())
        self.assertEqual(json.loads(output.getvalue().split(": ", 1)[1])["failure"], "internal")

    def test_public_cleanup_facts_retain_primary_failure_without_private_text(self):
        def fail(root, environment):
            try:
                raise capture.Failure("job_assignment", 5, "job_assign")
            finally:
                raise capture.Failure("cleanup", 5, "process_terminate")
        output = io.StringIO()
        with patch.object(capture, "guard"), patch.object(capture, "execute", side_effect=fail), contextlib.redirect_stdout(output):
            self.assertEqual(capture.main(), 1)
        facts = json.loads(output.getvalue().split(": ", 1)[1])
        self.assertEqual(facts["operation"], "process_terminate")
        self.assertEqual(facts["prior_failures"], [{"failure": "job_assignment", "status": 5, "operation": "job_assign"}])
        private = capture.Failure("private-value", "private-status", "private-operation")
        self.assertEqual(capture.failure_chain(private), [{"failure": "internal"}])
        with self.assertRaises(RuntimeError) as raised:
            try:
                raise private
            finally:
                raise RuntimeError("private-exception-body")
        self.assertEqual(capture.failure_chain(raised.exception), [{"failure": "internal"}])

    def test_cleanup_failure_revokes_prior_success(self):
        with tempfile.TemporaryDirectory() as directory:
            class UnsuccessfulCleanup:
                def __enter__(self):
                    return directory

                def __exit__(self, *args):
                    raise OSError("PRIVATE-CLEANUP-PATH")
            def success(root, environment):
                (root / "stage").write_text("complete")
            output = io.StringIO()
            with patch.object(capture, "guard"), patch.object(capture, "execute", side_effect=success), \
                    patch.object(capture.tempfile, "TemporaryDirectory", return_value=UnsuccessfulCleanup()), contextlib.redirect_stdout(output):
                self.assertEqual(capture.main(), 1)
            facts = json.loads(output.getvalue().split(": ", 1)[1])
            self.assertEqual(facts, {"passed": False, "stage": "complete", "failure": "internal",
                                     "diagnostics": {"test_log": "missing", "named_test_failed": False,
                                                     "panic_reason": "none", "fixture_stage": "unavailable",
                                                     "fixture_exit_code": None}})
            self.assertNotIn("PRIVATE", output.getvalue())

    def test_panic_diagnostics_accept_only_reviewed_prefixes_and_named_test(self):
        for thread_suffix in ("", " (1234)"):
            header = (f"thread '{capture.TARGET}'{thread_suffix} panicked at "
                      "PRIVATE\\tests\\windows_capture.rs:42:9:\n")
            for message, reason in capture.PANIC_REASONS.items():
                with self.subTest(message=message, suffix=thread_suffix):
                    self.assertEqual(capture.panic_reason(header + message), reason)
                    self.assertEqual(capture.panic_reason(header + message + ": PRIVATE-OS-ERROR"), reason)
            self.assertEqual(capture.panic_reason(header + "PRIVATE-UNKNOWN-PANIC"), "unknown")
            self.assertEqual(capture.panic_reason(header + "fixture window exited early-extra"), "unknown")
            self.assertEqual(capture.panic_reason(header + "x" * 2049), "unknown")
            self.assertEqual(capture.panic_reason(header + "fixture window exited early\n" + header), "ambiguous")
            self.assertEqual(capture.panic_reason(header.replace(capture.TARGET, "another_test") +
                                                  "fixture window exited early"), "none")
            self.assertEqual(capture.panic_reason(header.replace("windows_capture.rs", "other.rs") +
                                                  "fixture window exited early"), "none")

    def test_bounded_test_log_never_accepts_partial_oversized_or_missing_data(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "test.log"
            self.assertEqual(capture.bounded_test_output(path), ("missing", ""))
            path.write_bytes(b"a\r\nb\xff")
            self.assertEqual(capture.bounded_test_output(path), ("complete", "a\nb\ufffd"))
            path.write_bytes(b"x" * capture.MAX_TEST_LOG_BYTES)
            self.assertEqual(capture.bounded_test_output(path)[0], "complete")
            path.write_bytes(b"x" * (capture.MAX_TEST_LOG_BYTES + 1))
            self.assertEqual(capture.bounded_test_output(path), ("oversized", ""))
            self.assertFalse(capture.passed(capture.bounded_test_output(path)[1]))
            with patch.object(Path, "open", side_effect=PermissionError("PRIVATE-PATH")):
                self.assertEqual(capture.bounded_test_output(path), ("read_failed", ""))

    def test_fixture_diagnostics_reject_unknown_stages_and_non_u32_exit_codes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for stage in capture.FIXTURE_STAGES:
                (root / "fixture-stage").write_text(stage)
                self.assertEqual(capture.diagnostic_facts(root)["fixture_stage"], stage)
            for invalid in ("PRIVATE", "ready\nPRIVATE", "x" * 200):
                (root / "fixture-stage").write_text(invalid)
                self.assertEqual(capture.diagnostic_facts(root)["fixture_stage"], "unknown")
            (root / "fixture-stage").write_bytes(b"\xff")
            self.assertEqual(capture.diagnostic_facts(root)["fixture_stage"], "unavailable")
            for code in (0, 3, 0xC0000005, 0xFFFFFFFF):
                (root / "fixture-exit-code").write_text(str(code))
                self.assertEqual(capture.diagnostic_facts(root)["fixture_exit_code"], code)
            for invalid in ("-1", "true", "4294967296", "3\nPRIVATE", "x" * 200, "0" * 11):
                (root / "fixture-exit-code").write_text(invalid)
                self.assertIsNone(capture.diagnostic_facts(root)["fixture_exit_code"])

    def test_named_failure_diagnostics_survive_cleanup_without_private_payload(self):
        paths = []
        def fail(root, environment):
            paths.append(root)
            (root / "stage").write_text("window_ready")
            (root / "fixture-stage").write_text("interactive_check")
            (root / "fixture-exit-code").write_text("3")
            (root / "test.log").write_bytes(
                (f"test {capture.TARGET} ... FAILED\r\n"
                 f"thread '{capture.TARGET}' (42) panicked at PRIVATE\\windows_capture.rs:31:9:\r\n"
                 "fixture window exited early: PRIVATE-ERROR\r\n").encode())
            raise capture.Failure("capture", 101)
        output = io.StringIO()
        with patch.object(capture, "guard"), patch.object(capture, "execute", side_effect=fail), contextlib.redirect_stdout(output):
            self.assertEqual(capture.main(), 1)
        facts = json.loads(output.getvalue().split(": ", 1)[1])
        self.assertEqual(facts["diagnostics"], {"test_log": "complete", "named_test_failed": True,
                         "panic_reason": "fixture_exited", "fixture_stage": "interactive_check", "fixture_exit_code": 3})
        self.assertFalse(paths[0].exists())
        self.assertNotIn("PRIVATE", output.getvalue())

    def test_fixture_phases_and_panic_prefixes_match_reviewed_source(self):
        rust = (capture.REPO / "crates/morpheus-rtc/tests/windows_capture.rs").read_text()
        powershell = (capture.REPO / "scripts/windows_capture_window.ps1").read_text()
        import re
        self.assertEqual(set(re.findall(r'fixture.stage\("([a-z_]+)"\)', rust)), capture.STAGES - {"before_test"})
        self.assertEqual(set(re.findall(r"Write-FixtureStage '([a-z_]+)'", powershell)), capture.FIXTURE_STAGES)
        for prefix in capture.PANIC_REASONS:
            self.assertIn('"' + prefix + '"', rust)
        self.assertIn("Duration::from_secs(15)", rust)
        self.assertIn("Duration::from_secs(10)", rust)
        self.assertIn(".stdout(Stdio::null())", rust)
        self.assertIn(".stderr(Stdio::null())", rust)

    def test_fixture_uses_only_fixed_commands_and_guarded_child_identity(self):
        rust = (capture.REPO / "crates/morpheus-rtc/tests/windows_capture.rs").read_text()
        powershell = (capture.REPO / "scripts/windows_capture_window.ps1").read_text()
        self.assertIn("Some(fixture.child.id())", rust)
        self.assertIn("Some(title.as_str())", rust)
        self.assertIn("fixture requires one isolated display", rust)
        self.assertIn("owned fixture does not cover the full selected display", rust)
        self.assertNotIn("-Command", rust)
        self.assertIn("AllScreens.Count -ne 1", powershell)
        self.assertNotIn("Invoke-Expression", powershell)


class InstalledWindowsUpdateTests(unittest.TestCase):
    @staticmethod
    def _provider_msvc_fixture(root, generation="18"):
        program = root / "Program Files"
        program86 = root / "Program Files (x86)"
        installation = program / "Microsoft Visual Studio" / generation / "Enterprise"
        tool_root = installation / "VC/Tools/MSVC/14.51.36231"
        metadata = installation / "VC/Auxiliary/Build/Microsoft.VCToolsVersion.default.txt"
        metadata.parent.mkdir(parents=True)
        metadata.write_bytes(b"14.51.36231\r\n")
        for name in ("link.exe", "cl.exe", "lib.exe"):
            path = tool_root / "bin/Hostx64/x64" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"synthetic non-executed tool")
        for name in ("include", "lib/x64"):
            (tool_root / name).mkdir(parents=True, exist_ok=True)
        sdk = program86 / "Windows Kits/10"
        for version in ("10.0.22621.0", "10.0.26100.0"):
            for part, name in (("um", "kernel32.lib"), ("ucrt", "ucrt.lib")):
                path = sdk / "Lib" / version / part / "x64" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"synthetic non-executed library")
            for part in ("ucrt", "shared", "um", "winrt", "cppwinrt"):
                (sdk / "Include" / version / part).mkdir(parents=True, exist_ok=True)
        environment = {"PROGRAMFILES":str(program), "PROGRAMFILES(X86)":str(program86),
            "PATH":"untrusted-first-GNU-tool-directory", "LIB":"ambient-wrong-libraries",
            "INCLUDE":"ambient-wrong-headers", "VCINSTALLDIR":"ambient-partial-vcvars",
            "GIT_CONFIG_GLOBAL":"nul", "RUSTUP_TOOLCHAIN":"1.99.0"}
        return environment, installation, tool_root, sdk, metadata

    def test_msvc_build_environment_selects_protected_x64_tools_before_gnu_and_exact_sdk(self):
        for generation in ("18", "2022"):
            with self.subTest(generation=generation), tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary).resolve()
                environment,installation,tools,sdk,metadata=self._provider_msvc_fixture(root,generation)
                original=dict(environment);admissions=[]
                def checked(path,**options):
                    path=Path(path);self.assertTrue(path.exists());admissions.append((path,options));return path
                with patch.object(update.notice_source,"checked",side_effect=checked), \
                        patch.object(update.notices,"read_regular",side_effect=lambda path,bound:Path(path).read_bytes()):
                    selected=update.msvc_build_environment(environment)
                linker=tools/"bin/Hostx64/x64/link.exe"
                self.assertEqual(selected["CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER"],str(linker))
                self.assertEqual(selected["PATH"].split(update.os.pathsep)[0],str(linker.parent))
                self.assertEqual(selected["LIB"].split(update.os.pathsep),[str(tools/"lib/x64"),
                    str(sdk/"Lib/10.0.26100.0/um/x64"),str(sdk/"Lib/10.0.26100.0/ucrt/x64")])
                self.assertNotIn("ambient",selected["LIB"]+selected["INCLUDE"]+selected["VCINSTALLDIR"])
                self.assertIn(str(sdk/"Include/10.0.26100.0/cppwinrt"),selected["INCLUDE"].split(update.os.pathsep))
                self.assertEqual(selected["VSCMD_ARG_TGT_ARCH"],"x64")
                self.assertEqual(selected["WINDOWSSDKVERSION"],"10.0.26100.0"+update.os.sep)
                self.assertEqual(selected["GIT_CONFIG_GLOBAL"],"nul")
                self.assertEqual(selected["RUSTUP_TOOLCHAIN"],"1.99.0")
                self.assertIn((installation,{"directory":True}),admissions)
                for name in ("link.exe", "cl.exe", "lib.exe"):
                    self.assertIn((linker.parent/name,{}),admissions)
                self.assertEqual(environment,original)

    def test_msvc_sdk_admits_parent_before_leaf_and_skips_only_missing_partial_versions(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary).resolve()
            environment,installation,tools,sdk,metadata=self._provider_msvc_fixture(root)
            latest=sdk/"Lib/10.0.26100.0"
            (latest/"um/x64/kernel32.lib").unlink()
            def checked(path,**options):
                path=Path(path)
                if not path.exists():raise FileNotFoundError()
                return path
            with patch.object(update.notice_source,"checked",side_effect=checked), \
                    patch.object(update.notices,"read_regular",side_effect=lambda path,bound:Path(path).read_bytes()):
                selected=update.msvc_build_environment(environment)
                self.assertEqual(selected["WINDOWSSDKVERSION"],"10.0.22621.0"+update.os.sep)
            admissions=[]
            def unsafe(path,**options):
                path=Path(path);admissions.append((path,options))
                if path==latest/"um/x64":raise ValueError("unsafe SDK parent")
                return checked(path,**options)
            with patch.object(update.notice_source,"checked",side_effect=unsafe), \
                    patch.object(update.notices,"read_regular",side_effect=lambda path,bound:Path(path).read_bytes()):
                with self.assertRaises(ValueError):update.msvc_build_environment(environment)
            self.assertIn((latest/"um/x64",{"directory":True}),admissions)
            self.assertNotIn((latest/"um/x64/kernel32.lib",{}),admissions)

    def test_windows_build_passes_selected_msvc_linker_and_nonce_to_actual_cargo_command(self):
        class StopAfterCargo(Exception):pass
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary).resolve()/"run";root.mkdir();source=root/"old-source";source.mkdir()
            rustup=root/"rustup"
            cargo=rustup/"toolchains/1.99.0-x86_64-pc-windows-msvc/bin/cargo.exe"
            cargo.parent.mkdir(parents=True);cargo.write_bytes(b"synthetic pinned Cargo")
            original={"PATH":"original", "GIT_CONFIG_GLOBAL":"nul", "RUSTUP_HOME":str(rustup)}
            selected={"PATH":"protected-msvc-first", "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER":"protected-link.exe"}
            commands=update.Commands(root,original)
            commands.host_context = "synthetic-context"
            job=Mock()
            log=commands.logs/"0001.log";log.write_bytes(b"synthetic compiler output")
            def private_directory(path,**options):Path(path).mkdir(**options);return Path(path)
            security=types.SimpleNamespace(private_directory=private_directory)
            # Exercise build -> real compile_app -> start/wait. Only the owned
            # process boundary is mocked; no compiler is launched by this case.
            with patch.object(update,"export_source",return_value=(source,{"proof":"unchanged"})), \
                    patch.object(update.notice_source.S,"windows_security",return_value=security), \
                    patch.object(update.notices,"prepare",return_value={}), \
                    patch.object(update,"msvc_build_environment",return_value=selected) as select, \
                    patch.object(update,"checked",side_effect=lambda path,**options:Path(path)), \
                    patch.object(update.capture,"WindowsJob",return_value=job), \
                    patch.object(commands,"start",return_value=(10,log)) as start, \
                    patch.object(commands,"wait",side_effect=StopAfterCargo()) as waited:
                with self.assertRaises(StopAfterCargo):
                    update.build(commands,source,b"archive","0.1.0-updateqa.1","a"*32,"old",
                                 cargo,root/"bundle",root/"receipt","b"*40)
            select.assert_called_once_with(original)
            start.assert_called_once()
            invocation=start.call_args
            self.assertIs(invocation.args[0],job)
            self.assertEqual(invocation.args[1][:7],[cargo,"build","--release","--locked","-p","morpheus-app","--features"])
            self.assertEqual(invocation.args[1][7],"native-calls")
            self.assertEqual(invocation.args[1][8:],["--target-dir",root.parent/"t"])
            self.assertEqual(invocation.args[2]["CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER"],"protected-link.exe")
            self.assertEqual(invocation.args[2]["PATH"],"protected-msvc-first")
            self.assertEqual(invocation.args[2]["MORPHEUS_WINDOWS_UPDATE_ACCEPTANCE_BUILD"],"a"*32)
            self.assertEqual(invocation.args[2]["MORPHEUS_PACKAGE_FORMAT"],"nsis-payload-v2")
            self.assertEqual(invocation.args[2]["MORPHEUS_WINDOWS_UPDATE_CONTEXT_SHA256"],
                             update.hashlib.sha256(b"synthetic-context").hexdigest())
            self.assertNotIn(update.HOST_CONTEXT, invocation.args[2])
            self.assertEqual(invocation.args[3],source)
            waited.assert_called_once_with(job,10,3600)
            job.close.assert_called_once_with()
            self.assertFalse(commands.cleanup_failed)
            self.assertEqual(original,{"PATH":"original", "GIT_CONFIG_GLOBAL":"nul", "RUSTUP_HOME":str(rustup)})

    def test_msvc_build_environment_refuses_unsafe_tools_version_aliases_and_excessive_sdk_entries(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary).resolve()
            environment,installation,tools,sdk,metadata=self._provider_msvc_fixture(root)
            with patch.object(update.notice_source,"checked",side_effect=lambda path,**options:Path(path)), \
                    patch.object(update.notices,"read_regular",side_effect=lambda path,bound:Path(path).read_bytes()):
                metadata.write_bytes(b"../untrusted")
                with self.assertRaises(update.Failure):update.msvc_build_environment(environment)
                metadata.write_bytes(b"14.51.36231\n")
                (tools/"bin/Hostx64/x64/link.exe").unlink()
                with self.assertRaises(FileNotFoundError):update.msvc_build_environment(environment)
                (tools/"bin/Hostx64/x64/link.exe").write_bytes(b"synthetic non-executed linker")
                for index in range(65):(sdk/"Lib"/("irrelevant-"+str(index))).mkdir()
                with self.assertRaises(update.Failure):update.msvc_build_environment(environment)
            with patch.object(update.notice_source,"checked",side_effect=ValueError("unsafe provider path")), \
                    patch.object(update.notices,"read_regular") as read:
                with self.assertRaises(ValueError):update.msvc_build_environment(environment)
                read.assert_not_called()

    @staticmethod
    def _workspace_security_fixture(parent, calls):
        def check(path, **options):
            path=Path(path);calls.append(("check",path,options));return path
        def create(parent):
            path=parent/("morpheus-native-source-"+"b"*32);path.mkdir();calls.append(("reserve",path,{}));return path
        def private(path, *, parents=False, exist_ok=False):
            path=Path(path);calls.append(("private",path,{"parents":parents,"exist_ok":exist_ok}))
            path.mkdir(parents=parents,exist_ok=exist_ok);return path
        return types.SimpleNamespace(path=check,create_root=create,private_directory=private)

    @staticmethod
    def _workspace_archive():
        values={"Cargo.lock":b'version = 4\n[[package]]\nname = "morpheus-app"\nversion = "0.1.0"\n',
            "crates/morpheus-app/Cargo.toml":b'[package]\nname = "morpheus-app"\nversion = "0.1.0"\n',
            "vendor/fixture/README.md":b""}
        data=io.BytesIO()
        with tarfile.open(fileobj=data,mode="w:") as archive:
            for name,body in values.items():
                member=tarfile.TarInfo(name);member.mode=0o644;member.size=len(body)
                archive.addfile(member,io.BytesIO(body))
        return data.getvalue(),values

    def test_update_workspace_preserves_nonce_contract_and_cleans_precommand_refusals_only_when_empty(self):
        for retained_file in (False,True):
            with self.subTest(retained_file=retained_file), tempfile.TemporaryDirectory() as temporary:
                parent=Path(temporary).resolve();calls=[];security=self._workspace_security_fixture(parent,calls)
                original=RuntimeError("synthetic child creation refusal")
                def refuse(path,**options):
                    if retained_file:(Path(path).parent/"unexpected").write_bytes(b"must remain")
                    raise original
                security.private_directory=refuse
                with patch.object(Path,"home",return_value=parent), \
                        patch.object(update.notice_source.S,"windows_security",return_value=security):
                    with self.assertRaises(RuntimeError) as caught:update.reserve_workspace("a"*32)
                self.assertIs(caught.exception,original)
                outer=parent/("morpheus-native-source-"+"b"*32)
                self.assertEqual(outer.exists(),retained_file)
                if retained_file:self.assertEqual((outer/"unexpected").read_bytes(),b"must remain")
        for failure_at in ("environment","commands"):
            with self.subTest(failure_at=failure_at), tempfile.TemporaryDirectory() as temporary:
                parent=Path(temporary).resolve();calls=[];security=self._workspace_security_fixture(parent,calls)
                original=RuntimeError("synthetic pre-command refusal")
                args=types.SimpleNamespace(source=parent/"reviewed",gitleaks=parent/"scanner",gitleaks_sha256="b"*64,execute_on_free_hosted_runner=True)
                with patch.object(Path,"home",return_value=parent), \
                        patch.object(update.notice_source.S,"windows_security",return_value=security), \
                        patch.object(update,"guard"),patch.object(update,"checked",side_effect=lambda p,**kw:Path(p)), \
                        patch.object(update.revision,"expected_revision",return_value="c"*40), \
                        patch.object(update.revision,"verify_checkout",return_value="c"*40),patch.object(update,"digest",return_value="b"*64), \
                        patch.object(update,"private_environment",side_effect=original if failure_at=="environment" else None,return_value={}), \
                        patch.object(update,"Commands",side_effect=original) as commands:
                    with self.assertRaises(RuntimeError) as caught:update.execute(args)
                self.assertIs(caught.exception,original)
                self.assertFalse(any(parent.iterdir()))
                if failure_at=="environment":commands.assert_not_called()
                else:
                    outer=commands.call_args.args[0].parent
                    self.assertEqual(commands.call_args.args[1]["RUNNER_TEMP"],str(outer))
                    self.assertRegex(commands.call_args.args[0].name,r"^morpheus-windows-updateqa-[0-9a-f]{32}$")

    def test_update_source_export_uses_private_directories_exact_bytes_and_refuses_unsafe_or_existing_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            parent=Path(temporary).resolve();calls=[];security=self._workspace_security_fixture(parent,calls)
            root=parent/"run";root.mkdir();archive,original=self._workspace_archive();commands=types.SimpleNamespace(root=root)
            with patch.object(update.notice_source.S,"windows_security",return_value=security), \
                    patch.object(tarfile.TarFile,"extractall",side_effect=AssertionError("generic tar extraction must not run")):
                exported,proof=update.export_source(commands,parent,archive,"0.1.0-updateqa.1","old")
                self.assertEqual(proof,update.revision.verify_versioned_export(exported,archive,"0.1.0-updateqa.1"))
                for name,body in original.items():
                    self.assertEqual((exported/name).read_bytes(),update.revision.versioned_source_bytes(name,body,"0.1.0-updateqa.1"))
                    self.assertIn(("check",exported/name,{"private":True}),calls)
                for directory in (exported,exported/"crates/morpheus-app",exported/"vendor/fixture"):
                    self.assertTrue(any(kind=="private" and path==directory for kind,path,options in calls))
                with self.assertRaises(FileExistsError):update.export_source(commands,parent,archive,"0.1.0-updateqa.1","old")
                for name in ("../outside","vendor/NUL/file","vendor/alias:stream/file"):
                    data=io.BytesIO()
                    with tarfile.open(fileobj=data,mode="w:") as tar:
                        item=tarfile.TarInfo(name);item.mode=0o644;item.size=1;tar.addfile(item,io.BytesIO(b"x"))
                    with self.assertRaises(ValueError):update.export_source(commands,parent,data.getvalue(),"0.1.0-updateqa.1","new")
                    self.assertFalse((root/"new-source").exists())

    def test_compiler_tree_cleanup_requires_both_original_identities(self):
        with tempfile.TemporaryDirectory() as temporary:
            parent=Path(temporary).resolve()
            security=self._workspace_security_fixture(parent,[])
            workspace=security.create_root(parent)
            target=security.private_directory(workspace/"t")
            retained=workspace/"case"
            retained.write_bytes(b"fixture")
            outer=(workspace.stat().st_dev,workspace.stat().st_ino)
            inner=(target.stat().st_dev,target.stat().st_ino)
            with patch.object(Path,"home",return_value=parent), \
                    patch.object(update.notice_source.S,"windows_security",return_value=security):
                for first,second in ((outer,(-1,-1)),((-1,-1),inner)):
                    with self.assertRaises(update.Failure):
                        update.remove_compiler_target(workspace,first,second,update.time.monotonic()+30)
                    self.assertTrue(target.exists())
                update.remove_compiler_target(workspace,outer,inner,update.time.monotonic()+30)
                self.assertFalse(target.exists())
                self.assertEqual(retained.read_bytes(),b"fixture")

    def test_update_owned_readonly_cleanup_wires_outer_authority_and_refuses_foreign_or_changed_inner_root(self):
        real_rmtree=update.shutil.rmtree
        class WindowsOS:
            name="nt"
            def __getattr__(self,name):return getattr(update_os,name)
        update_os=update.os
        for refusal in (None,"foreign","changed_root","other_error"):
            with self.subTest(refusal=refusal),tempfile.TemporaryDirectory() as temporary:
                parent=Path(temporary).resolve();calls=[];security=self._workspace_security_fixture(parent,calls)
                workspace=parent/("morpheus-native-source-"+"b"*32);workspace.mkdir()
                root=workspace/("morpheus-windows-updateqa-"+"a"*32);root.mkdir()
                target=root/"synthetic-git/objects/pack/fixture.pack";target.parent.mkdir(parents=True)
                target.write_bytes(b"owned readonly fixture");target.chmod(update.stat.S_IREAD)
                outer=workspace.lstat();inner=root.lstat();outer_id=(outer.st_dev,outer.st_ino);inner_id=(inner.st_dev,inner.st_ino)
                error=PermissionError(13,"private-cleanup-error");error.winerror=5 if refusal!="other_error" else 32
                def delegate(authority,identity,function,path,caught):
                    self.assertEqual((authority,identity),(workspace,outer_id))
                    self.assertIs(caught,error);self.assertIs(function,update_os.unlink)
                    self.assertEqual(Path(path),target)
                    # Test double for the reviewed helper; Windows unlink also
                    # needs the known synthetic readonly attribute cleared.
                    Path(path).chmod(update.stat.S_IWRITE)
                    function(path)
                def remove(path,*,onexc):
                    self.assertEqual(path,root)
                    if refusal=="changed_root":inner_id_bad=(inner_id[0],inner_id[1]+1)
                    else:inner_id_bad=inner_id
                    callback_path=workspace/"foreign-leaf" if refusal=="foreign" else target
                    if refusal=="changed_root":
                        original=root.lstat()
                        with patch.object(Path,"lstat",autospec=True,side_effect=lambda p:
                                types.SimpleNamespace(st_dev=inner_id_bad[0],st_ino=inner_id_bad[1]) if p==root else original):
                            onexc(update_os.unlink,callback_path,error)
                    else:onexc(update_os.unlink,callback_path,error)
                    real_rmtree(path)
                with patch.object(Path,"home",return_value=parent),patch.object(update,"os",WindowsOS()), \
                        patch.object(update.notice_source.S,"windows_security",return_value=security), \
                        patch.object(update.notice_source,"_remove_readonly_owned_leaf",side_effect=delegate) as retry, \
                        patch.object(update.shutil,"rmtree",side_effect=remove):
                    if refusal is None:
                        update.remove_owned_workspace(workspace,outer_id,root,inner_id)
                        retry.assert_called_once();self.assertFalse(workspace.exists())
                    elif refusal=="other_error":
                        with self.assertRaises(PermissionError) as caught:update.remove_owned_workspace(workspace,outer_id,root,inner_id)
                        self.assertIs(caught.exception,error);retry.assert_not_called()
                    else:
                        with self.assertRaises(update.Failure):update.remove_owned_workspace(workspace,outer_id,root,inner_id)
                        retry.assert_not_called()
                if refusal is not None:
                    self.assertTrue(target.exists())
                    target.chmod(update.stat.S_IWRITE)

        for action in ("too_many","invalid_last"):
            with self.subTest(profile_preflight=action),tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary).resolve()/"synthetic-run";profile=root/"tools-home/home"
                entries=[(profile,["j"+str(index) for index in range(65 if action=="too_many" else 64)],[])]
                if action=="invalid_last":entries.append((root/"old-source",["unknown-junction"],[]))
                root_info=types.SimpleNamespace(st_dev=1,st_ino=2)
                leaf_info=types.SimpleNamespace(st_dev=1,st_ino=3,st_mode=update.stat.S_IFDIR,
                    st_birthtime_ns=100,st_mtime_ns=100,st_file_attributes=0x410,st_reparse_tag=0xa0000003,
                    st_nlink=1,st_size=0)
                def named(path):return root_info if path==root else leaf_info
                security=Mock()
                with patch.object(update,"os",WindowsOS()),patch.object(update_os,"walk",return_value=entries), \
                        patch.object(Path,"lstat",named),patch.object(update.notice_source.S,"windows_security",return_value=security), \
                        patch.object(update.shutil,"rmtree") as removed,self.assertRaises(update.Failure):
                    update.remove_owned_root(root,(1,2),root.parent,(1,1),deadline=None)
                security.unlink_private_profile_junction.assert_not_called();removed.assert_not_called()

        for action in ("first_walk_error","post_unlink_walk_error"):
            with self.subTest(profile_enumeration=action),tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary).resolve()/"synthetic-run";root.mkdir()
                remaining=root/"remaining";remaining.write_bytes(b"retain after refused cleanup")
                foreign=Path(temporary).resolve()/"foreign-canary";foreign.write_bytes(b"untouched")
                profile=root/"tools-home/home";junction=profile/"junction"
                root_info=types.SimpleNamespace(st_dev=1,st_ino=2)
                leaf_info=types.SimpleNamespace(st_dev=1,st_ino=3,st_mode=update.stat.S_IFDIR,
                    st_birthtime_ns=100,st_mtime_ns=100,st_file_attributes=0x410,st_reparse_tag=0xa0000003,
                    st_nlink=1,st_size=0)
                def named(path):return root_info if path==root else leaf_info
                walks=[];observed=[];security=Mock()
                def enumerate_tree(path,*,followlinks,onerror):
                    self.assertEqual(path,root);self.assertIs(followlinks,False)
                    walks.append(path)
                    if len(walks)==1:
                        yield profile,[junction.name],[]
                        if action=="first_walk_error":
                            observed.append("preflight_error")
                            onerror(PermissionError(13,"private subtree must not be reflected"))
                    else:
                        observed.append("recensus_error")
                        onerror(OSError(5,"private subtree must not be reflected"))
                with patch.object(update,"os",WindowsOS()),patch.object(update_os,"walk",side_effect=enumerate_tree), \
                        patch.object(Path,"lstat",named),patch.object(update.notice_source.S,"windows_security",return_value=security), \
                        patch.object(update.shutil,"rmtree") as removed,self.assertRaises(update.Failure):
                    update.remove_owned_root(root,(1,2),root.parent,(1,1),deadline=update.time.monotonic()+30)
                removed.assert_not_called()
                self.assertEqual(observed,["preflight_error" if action=="first_walk_error" else "recensus_error"])
                if action=="first_walk_error":
                    security.unlink_private_profile_junction.assert_not_called();self.assertEqual(len(walks),1)
                else:
                    security.unlink_private_profile_junction.assert_called_once()
                    self.assertEqual(security.unlink_private_profile_junction.call_args.args[4],junction)
                    self.assertEqual(len(walks),2)  # One authorized unlink cannot qualify a failed recensus.
                self.assertEqual(remaining.read_bytes(),b"retain after refused cleanup")
                self.assertEqual(foreign.read_bytes(),b"untouched")

    def test_cleanup_origin_never_discloses_paths_or_unscanned_sites(self):
        with tempfile.TemporaryDirectory() as temporary:
            commands = update.Commands(Path(temporary).resolve(), {})
            commands.cleanup_site = "inventory"
            for scanned in (True, False):
                result = update.gate_failure_diagnostic(commands, "complete", "compiler", scanned, False)
                self.assertEqual(result["cleanup_site"], "inventory" if scanned else None)
            commands.cleanup_site = "private-path"
            result = update.gate_failure_diagnostic(commands, "complete", "workspace", True, False)
            self.assertIsNone(result["cleanup_site"])
            self.assertNotIn("private-path", json.dumps(result))

    def test_update_cleanup_refusal_diagnostic_keeps_only_builtin_category_and_bounded_numeric_codes(self):
        for code in (5,32,206):
            error=PermissionError(13,"private-path-and-error-body");error.winerror=code
            facts=update._cleanup_refusal_diagnostic(error)
            self.assertEqual(facts,{"category":"os_error","errno":13,"winerror":code})
            self.assertNotIn("private-",json.dumps(facts))
        class Foreign(Exception):
            @property
            def errno(self):raise AssertionError("foreign attribute must not be inspected")
            @property
            def winerror(self):raise AssertionError("foreign attribute must not be inspected")
        self.assertEqual(update._cleanup_refusal_diagnostic(Foreign()),{"category":"other","errno":None,"winerror":None})
        self.assertEqual(update._cleanup_refusal_diagnostic(update.Failure()),{"category":"guard","errno":None,"winerror":None})
        with tempfile.TemporaryDirectory() as temporary:
            commands=update.Commands(Path(temporary).resolve(),{})
            facts={"category":"os_error","errno":13,"winerror":5}
            value=update.gate_failure_diagnostic(commands,"build-old","workspace",True,False,facts)
            self.assertEqual(value["cleanup_refusal"],facts)
            self.assertFalse(value["passed"])
            for bad in (facts|{"winerror":True},facts|{"winerror":65536},facts|{"message":"private"},facts|{"category":"private"}):
                self.assertIsNone(update.gate_failure_diagnostic(commands,"build-old","workspace",True,False,bad))

    @unittest.skipUnless(sys.platform=="win32","actual Windows protected update workspace and source ACL reads")
    def test_update_workspace_actual_windows_acl_source_reads_and_cleanup_preserve_actor_parent(self):
        workspace,workspace_identity,root,identity=update.reserve_workspace("a"*32)
        archive,original=self._workspace_archive()
        exported,proof=update.export_source(types.SimpleNamespace(root=root),root,archive,"0.1.0-updateqa.1","old")
        security=update.notice_source.S.windows_security()
        security.path(workspace,directory=True,private=True);security.path(root,directory=True,private=True)
        for name,body in original.items():
            expected=update.revision.versioned_source_bytes(name,body,"0.1.0-updateqa.1")
            self.assertEqual(update.notices.read_regular(exported/name,1024,allow_empty=True),expected)
        self.assertEqual(root,workspace/("morpheus-windows-updateqa-"+"a"*32))
        # Real readonly loose/pack leaves must be removed through the original
        # strict Windows handle/ACL primitive, not a mocked permission bypass.
        security.private_directory(root/"synthetic-git/objects/aa",parents=True)
        security.private_directory(root/"synthetic-git/objects/pack")
        readonly=[root/"synthetic-git/objects/aa/fixture",root/"synthetic-git/objects/pack/fixture.pack"]
        for target in readonly:
            target.write_bytes(b"owned synthetic Git object")
            update.os.chmod(target,update.stat.S_IREAD)
            security.path(target,private=True)
            self.assertTrue(target.lstat().st_file_attributes & 1)
        # A real junction points at a separate protected canary root. Unlink
        # only the junction object; never enumerate or delete through it.
        external=security.create_root(security.path(Path.home().resolve(),directory=True))
        external_info=external.lstat();external_identity=(external_info.st_dev,external_info.st_ino)
        canary=external/"canary.txt";canary.write_bytes(b"external synthetic target must survive")
        security.path(canary,private=True)
        junction=security.private_directory(root/"tools-home/home/AppData/Local/Microsoft/Windows/cache/junction",parents=True)
        substitute=("\\??\\"+str(external)).encode("utf-16le")
        display=str(external).encode("utf-16le")
        payload=struct.pack("<HHHH",0,len(substitute),len(substitute)+2,len(display))+substitute+b"\0\0"+display+b"\0\0"
        buffer=struct.pack("<IHH",0xa0000003,len(payload),0)+payload
        self.assertLessEqual(len(buffer),16384)
        control=security.k.DeviceIoControl
        control.argtypes=[ctypes.c_void_p,ctypes.c_uint32,ctypes.c_void_p,ctypes.c_uint32,ctypes.c_void_p,ctypes.c_uint32,ctypes.POINTER(ctypes.c_uint32),ctypes.c_void_p]
        control.restype=ctypes.c_int
        opened=security.k.CreateFileW(str(junction),0x40000000|0x20000,0,None,3,0x02200000,None)
        self.assertNotIn(opened,(None,ctypes.c_void_p(-1).value))
        try:
            storage=ctypes.create_string_buffer(buffer);returned=ctypes.c_uint32()
            self.assertTrue(control(opened,0x000900a4,storage,len(buffer),None,0,ctypes.byref(returned),None))
        finally:
            self.assertTrue(security.k.CloseHandle(opened))
        observed=junction.lstat()
        self.assertEqual(observed.st_reparse_tag,0xa0000003)
        self.assertTrue(observed.st_file_attributes&0x400)
        # Exercise the denied-directory callback against the actual filesystem,
        # even on runners where RemoveDirectory accepts a readonly directory.
        empty = security.private_directory(root / "readonly-directory")
        update.os.chmod(empty, update.stat.S_IREAD)
        self.assertTrue(empty.lstat().st_file_attributes & 1)
        real_rmtree = update.shutil.rmtree
        def denied_once(selected, *, onexc):
            self.assertEqual(selected, root)
            error = PermissionError(13, "synthetic access denial")
            error.winerror = 5
            onexc(update.os.rmdir, str(empty), error)
            self.assertFalse(empty.exists())
            real_rmtree(selected, onexc=onexc)
        with patch.object(update.shutil, "rmtree", side_effect=denied_once), patch.object(
                update.notice_source, "_remove_readonly_owned_leaf",
                wraps=update.notice_source._remove_readonly_owned_leaf) as retried:
            update.remove_owned_workspace(workspace,workspace_identity,root,identity,deadline=update.time.monotonic()+30)
        self.assertEqual(canary.read_bytes(),b"external synthetic target must survive")
        security.path(external,directory=True,private=True)
        self.assertEqual((external.lstat().st_dev,external.lstat().st_ino),external_identity)
        self.assertEqual({path.name for path in external.iterdir()},{"canary.txt"})
        security.path(canary,private=True);canary.unlink();external.rmdir()
        self.assertCountEqual([Path(call.args[3]) for call in retried.call_args_list],readonly)
        self.assertTrue(all(call.args[:2]==(workspace,workspace_identity) for call in retried.call_args_list))
        self.assertFalse(workspace.exists())

    def test_installed_update_gate_observations_preserve_wait_drain_close_refusals(self):
        with tempfile.TemporaryDirectory() as temporary:
            commands=update.Commands(Path(temporary).resolve(),{})
            job=Mock(); job.kernel.WaitForSingleObject.return_value=258
            commands.bounded_logs=Mock(); commands.deadline=0
            with patch.object(update.time,"monotonic",return_value=1):
                with self.assertRaises(update.Failure):commands.wait(job,17,5)
            self.assertEqual(commands.command_phase,"process_wait")
            job.kernel.WaitForSingleObject.assert_called_once_with(17,0)
            job.active.return_value=1
            with patch.object(update.time,"monotonic",return_value=1):
                with self.assertRaises(update.Failure):commands.empty(job)
            self.assertEqual(commands.command_phase,"drain_deadline")
            job.active.assert_called_once_with()
            error=capture.Failure("cleanup",operation="job_drain")
            job.close.side_effect=error
            with self.assertRaises(capture.Failure) as caught:commands.close_job(job)
            self.assertIs(caught.exception,error);job.close.assert_called_once_with()
            self.assertTrue(commands.cleanup_failed)
            facts=update.gate_failure_diagnostic(commands,"build-old","job_gate",False,False)
            self.assertEqual(facts["job_close_refusal"],{"code":"cleanup","operation":"job_drain"})
            class Foreign(capture.Failure):pass
            job.close.side_effect=Foreign("cleanup",operation="job_drain")
            with self.assertRaises(Foreign):commands.close_job(job)
            self.assertIsNone(commands.close_refusal)
            class BrokenMembership:
                def __contains__(self,value):raise MemoryError("private-observer-refusal")
            job.close.side_effect=error
            commands.cleanup_failed=False
            with patch.object(capture,"FAILURES",BrokenMembership()):
                with self.assertRaises(capture.Failure) as caught:commands.close_job(job)
            self.assertIs(caught.exception,error)
            self.assertTrue(commands.cleanup_failed)

    def test_windows_inventory_observations_are_bounded_and_closed(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            commands = update.Commands(root, {})
            install = root / "installed"
            (install / "themes").mkdir(parents=True)
            self.assertEqual(update.install_layout(install), "missing")
            (install / "licenses").mkdir()
            self.assertEqual(update.install_layout(install), "expected")
            (install / "themes/private-canary").mkdir()
            self.assertEqual(update.install_layout(install), "nested")
            (install / "themes/private-canary").rmdir()
            for index in range(17):
                (install / str(index)).touch()
            self.assertEqual(update.install_layout(install), "limit")
            commands.actor_step = "folder_name"
            commands.setup_layout, commands.actor_layout = "expected", "private-canary"
            for scanned in (True, False):
                facts = update.gate_failure_diagnostic(commands, "invalid-signature", "registry", scanned, False)
                self.assertEqual(facts["setup_layout"], "expected" if scanned else None)
                self.assertIsNone(facts["actor_layout"])
                self.assertNotIn("private-canary", json.dumps(facts))

    def test_installed_update_gate_scan_counts_literal_exits_timeout_and_refusal(self):
        with tempfile.TemporaryDirectory() as temporary:
            commands=update.Commands(Path(temporary).resolve(),{})
            for index in range(5):(commands.logs/(str(index)+".log")).write_bytes(b"private-canary-never-emitted")
            outcomes=[types.SimpleNamespace(returncode=0),types.SimpleNamespace(returncode=1),
                types.SimpleNamespace(returncode=2),subprocess.TimeoutExpired("private-argv",60),OSError("private-error")]
            with patch.object(update,"checked",side_effect=lambda p,**kw:Path(p)), \
                    patch.object(update.subprocess,"run",side_effect=outcomes) as scanner:
                with self.assertRaises(update.Failure):commands.scan(Path("scanner"))
            self.assertEqual(scanner.call_count,5)
            for call in scanner.call_args_list:
                self.assertEqual(call.kwargs["timeout"],60)
                self.assertEqual(call.kwargs["stdout"],subprocess.DEVNULL)
                self.assertEqual(call.kwargs["stderr"],subprocess.DEVNULL)
            facts=update.gate_failure_diagnostic(commands,"build-old","complete",False,True)
            self.assertEqual(facts["scan_counts"],dict(success=1,exit_one=1,other_exit=1,timeout=1,refusal=1))
            self.assertFalse(facts["private_log_scan_passed"])
            self.assertNotIn("private-",json.dumps(facts))
            self.assertIsNone(update.failure_diagnostic(commands,"build-old",None,False,True))
            commands.command_phase="private-path-or-body"
            self.assertIsNone(update.gate_failure_diagnostic(commands,"build-old","complete",False,True))
            commands.command_phase="complete";commands.scan_counts["success"]=True
            self.assertIsNone(update.gate_failure_diagnostic(commands,"build-old","complete",False,True))

    def test_installed_update_gate_finalization_emits_only_closed_metadata_after_refusal(self):
        for scan_fails,cleanup_fails in ((True,False),(False,True)):
            with self.subTest(scan_fails=scan_fails),tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary).resolve();output=io.StringIO();events=[]
                commands=update.Commands(root,{"RUSTUP_HOME":str(root)})
                retained_log=commands.logs/"0001.log"
                retained_log.write_bytes(b"synthetic-private-evidence")
                error=OSError("private-refusal-body")
                commands.run=Mock(side_effect=[b"cargo-packager 0.11.8",update.Failure()])
                def scan(scanner):
                    events.append("scan");commands.scan_phase="result"
                    if scan_fails:
                        commands.scan_counts["other_exit"]=1
                        raise error
                    commands.scan_phase="complete"
                commands.scan=scan
                def cleanup(*args,deadline=None):
                    events.append("cleanup")
                    if cleanup_fails:raise error
                args=types.SimpleNamespace(source=root/"reviewed",gitleaks=root/"scanner.exe",
                    gitleaks_sha256="b"*64,execute_on_free_hosted_runner=True)
                def reserve(nonce):
                    return root,(1,2),root,(3,4)
                with contextlib.redirect_stderr(output),patch.object(update,"guard"), \
                        patch.object(update,"checked",side_effect=lambda p,**kw:Path(p)), \
                        patch.object(update.revision,"expected_revision",return_value="c"*40), \
                        patch.object(update.revision,"verify_checkout",return_value="c"*40), \
                        patch.object(update,"digest",return_value="b"*64), \
                        patch.object(update,"private_environment",return_value={"RUSTUP_HOME":str(root)}), \
                        patch.object(update,"reserve_workspace",side_effect=reserve), \
                        patch.object(update,"Commands",return_value=commands), \
                        patch.object(update.notice_source,"system_git",return_value=root/"git.exe"), \
                        patch.object(update,"absent_registry"),patch.object(update,"remove_owned_workspace",side_effect=cleanup):
                    with self.assertRaises(OSError) as caught:update.execute(args)
                self.assertIs(caught.exception,error);self.assertEqual(events,["scan"] if scan_fails else ["scan","cleanup"])
                self.assertTrue(retained_log.exists(),"failed scan or cleanup retains this owned fixture")
                line,=output.getvalue().splitlines()
                facts=json.loads(line.removeprefix("MORPHEUS_WINDOWS_UPDATE_GATE_DIAGNOSTIC "))
                self.assertEqual(facts["cleanup_phase"],"scan_gate" if scan_fails else "workspace")
                self.assertEqual(facts["private_log_scan_passed"],not scan_fails)
                self.assertFalse(facts["cleanup_passed"])
                self.assertFalse(facts["passed"])
                self.assertNotIn("private-",output.getvalue())
                self.assertNotIn("CARGO_DIAGNOSTIC",output.getvalue())

    def test_installed_update_failure_diagnostic_keeps_only_scanned_clean_closed_stage_and_owned_site(self):
        commands=types.SimpleNamespace(cleanup_failed=False,build_substage="notices_prepare")
        site={"module":"native_notices","line":171}
        value=update.failure_diagnostic(commands,"build-old",site,True,True)
        self.assertEqual(value,{"schema":1,"check":"windows_update_failure_diagnostic",
            "stage":"build-old","build_substage":"notices_prepare","site":site,
            "private_log_scan_passed":True,"cleanup_passed":True,"passed":False,"distribution_ready":False})
        for scanned,cleaned in ((False,True),(True,False),(1,True),(True,1)):
            self.assertIsNone(update.failure_diagnostic(commands,"build-old",site,scanned,cleaned))
        for bad in ({"module":"private-path","line":171}, {"module":"native_notices","line":True},
                    {"module":"native_notices","line":100000},site|{"body":"private-body"}):
            self.assertIsNone(update.failure_diagnostic(commands,"build-old",bad,True,True))
        self.assertIsNone(update.failure_diagnostic(commands,"private-stage",site,True,True))
        commands.build_substage="private-substage"
        self.assertEqual(update.failure_diagnostic(commands,"build-old",None,True,True)["build_substage"],"unavailable")
        commands.build_substage="notices_prepare"
        self.assertEqual(update.failure_diagnostic(commands,"signing",None,True,True)["build_substage"],"unavailable")
        commands.cleanup_failed=True
        self.assertIsNone(update.failure_diagnostic(commands,"build-old",site,True,True))

    def test_installed_update_failure_diagnostic_waits_for_scan_and_cleanup_without_replacing_refusal(self):
        class PrivateFailure(Exception):pass
        for scan_fails,cleanup_fails in ((False,False),(True,False),(False,True)):
            with self.subTest(scan_fails=scan_fails,cleanup_fails=cleanup_fails), tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary).resolve();output=io.StringIO();events=[]
                failure=PrivateFailure("private-body-path-argv-must-not-appear")
                commands=Mock(cleanup_failed=False,environment={"RUSTUP_HOME":str(root)})
                commands.run.side_effect=[b"cargo-packager 0.11.8",failure]
                def scan(scanner):
                    self.assertEqual(output.getvalue(),"");events.append("scan")
                    if scan_fails:raise PrivateFailure("private-scan-refusal")
                def cleanup(path,identity):
                    self.assertEqual(output.getvalue(),"");events.append("cleanup")
                    if cleanup_fails:raise PrivateFailure("private-cleanup-refusal")
                commands.scan.side_effect=scan
                args=types.SimpleNamespace(source=root/"reviewed",gitleaks=root/"scanner.exe",
                    gitleaks_sha256="b"*64,execute_on_free_hosted_runner=True)
                def reserve(nonce):
                    workspace=root/("morpheus-native-source-"+"b"*32);workspace.mkdir()
                    run=workspace/("morpheus-windows-updateqa-"+nonce);run.mkdir()
                    return workspace,(workspace.stat().st_dev,workspace.stat().st_ino),run,(run.stat().st_dev,run.stat().st_ino)
                with contextlib.redirect_stderr(output), \
                        patch.dict(update.os.environ,{"RUNNER_TEMP":str(root)},clear=True), \
                        patch.object(update,"guard"),patch.object(update,"checked",side_effect=lambda p,**kw:Path(p)), \
                        patch.object(update.revision,"expected_revision",return_value="c"*40), \
                        patch.object(update.revision,"verify_checkout",return_value="c"*40), \
                        patch.object(update,"digest",return_value="b"*64), \
                        patch.object(update.secrets,"token_hex",return_value="a"*32), \
                        patch.object(update,"private_environment",return_value={"RUSTUP_HOME":str(root)}), \
                        patch.object(update,"reserve_workspace",side_effect=reserve), \
                        patch.object(update,"Commands",return_value=commands), \
                        patch.object(update.notice_source,"system_git",return_value=root/"git.exe"), \
                        patch.object(update.notice_source,"_notice_failure_site",return_value={"module":"native_notices","line":171}), \
                        patch.object(update,"absent_registry"),patch.object(update,"remove_owned_workspace",side_effect=lambda workspace,workspace_identity,run,identity,deadline=None:cleanup(run,identity)):
                    with self.assertRaises(PrivateFailure) as caught:update.execute(args)
                self.assertEqual(events,["scan"] if scan_fails else ["scan","cleanup"])
                self.assertNotIn("private-",output.getvalue())
                if scan_fails or cleanup_fails:self.assertEqual(output.getvalue(),"")
                else:
                    self.assertIs(caught.exception,failure)
                    line,=output.getvalue().splitlines()
                    value=json.loads(line.removeprefix("MORPHEUS_WINDOWS_UPDATE_FAILURE_DIAGNOSTIC "))
                    self.assertEqual(value["stage"],"source-export")
                    self.assertFalse(value["passed"])

    def test_installed_update_selects_fixed_git_without_path_or_generic_file_admission(self):
        class ArchiveReached(Exception):
            pass
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            selected = root / "provider/Git/cmd/git.exe"
            selected.parent.mkdir(parents=True)
            selected.write_bytes(b"synthetic protected provider Git")
            alias = root / "path/Git/bin/git.exe"
            alias.parent.mkdir(parents=True)
            update.os.link(selected, alias)
            self.assertEqual(selected.stat().st_nlink, 2)
            commands = Mock(cleanup_failed=False, environment={"RUSTUP_HOME":str(root)})
            commands.run.side_effect = [b"cargo-packager 0.11.8", ArchiveReached()]
            args = types.SimpleNamespace(source=root / "reviewed", gitleaks=root / "scanner.exe",
                gitleaks_sha256="b" * 64, execute_on_free_hosted_runner=True)
            def reserve(nonce):
                workspace=root/("morpheus-native-source-"+"b"*32);workspace.mkdir()
                run=workspace/("morpheus-windows-updateqa-"+nonce);run.mkdir()
                return workspace,(workspace.stat().st_dev,workspace.stat().st_ino),run,(run.stat().st_dev,run.stat().st_ino)
            def checked(path, **kwargs):
                if Path(path) in {selected, alias}:
                    raise AssertionError("system Git must not enter private single-link admission")
                return Path(path)
            with (patch.dict(update.os.environ, {"RUNNER_TEMP":str(root)}, clear=True),
                  patch.object(update, "guard"), patch.object(update, "checked", side_effect=checked),
                  patch.object(update.revision, "expected_revision", return_value="c" * 40),
                  patch.object(update.revision, "verify_checkout", return_value="c" * 40),
                  patch.object(update, "digest", return_value="b" * 64),
                  patch.object(update.secrets, "token_hex", return_value="a" * 32),
                  patch.object(update, "private_environment", return_value={"RUSTUP_HOME":str(root)}),
                  patch.object(update, "reserve_workspace", side_effect=reserve),
                  patch.object(update, "Commands", return_value=commands),
                  patch.object(update.notice_source, "system_git", return_value=selected) as system_git,
                  patch.object(update.shutil, "which") as path_lookup,
                  patch.object(update, "absent_registry"), patch.object(update, "remove_owned_workspace")):
                with self.assertRaises(ArchiveReached):
                    update.execute(args)
            system_git.assert_called_once_with()
            path_lookup.assert_not_called()
            self.assertEqual(commands.run.call_args_list[1].args[0][0], selected)
            self.assertEqual(commands.run.call_args_list[1].args[0][1:3], ["archive", "--format=tar"])
            commands.scan.assert_called_once_with(args.gitleaks)

    def test_installed_update_git_acl_is_rechecked_before_every_spawn_and_aliases_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            git = root / "provider/git.exe"
            git.parent.mkdir(); git.write_bytes(b"synthetic protected provider Git")
            alias = root / "other/Git.ExE"
            alias.parent.mkdir(); update.os.link(git, alias)
            commands = update.Commands(root,{})
            job = Mock(); job.spawn.return_value = 77
            # The generic data-file validator retains its original link rule.
            with self.assertRaises(update.Failure):
                update.checked(git)
            with patch.object(update.notice_source, "system_git",
                              side_effect=[git, ValueError("synthetic changed ACL")]) as system_git:
                handle, log = commands.start(job, [git, "archive"], cwd=root)
                self.assertEqual(handle, 77)
                self.assertTrue(log.is_file())
                self.assertEqual(system_git.call_count, 1)
                with self.assertRaises(ValueError):
                    commands.start(job, [git, "archive"], cwd=root)
            self.assertEqual(system_git.call_count, 2)
            self.assertEqual(job.spawn.call_count, 1)
            self.assertEqual(commands.sequence, 1)
            self.assertEqual(len(list(commands.logs.iterdir())), 1)
            with patch.object(update.notice_source, "system_git", return_value=git) as system_git:
                with self.assertRaises(update.Failure):
                    commands.start(job, [alias, "archive"], cwd=root)
            system_git.assert_called_once_with()
            self.assertEqual(job.spawn.call_count, 1)
            self.assertEqual(commands.sequence, 1)
            self.assertEqual(len(list(commands.logs.iterdir())), 1)

    def test_installed_update_requires_public_owner_manual_standard_windows_selection(self):
        env = {"GITHUB_ACTIONS":"true", "RUNNER_ENVIRONMENT":"github-hosted", "RUNNER_OS":"Windows",
               "GITHUB_REPOSITORY":"brk275/Morpheus", "GITHUB_REF":"refs/heads/main",
               "GITHUB_EVENT_NAME":"workflow_dispatch", "GITHUB_ACTOR":"brk275",
               "GITHUB_TRIGGERING_ACTOR":"brk275", "IMAGEOS":"win25",
               "MORPHEUS_PACKAGE_SOURCE_REVISION":"a"*40, "GITHUB_SHA":"b"*40}
        inputs = {"platform":"windows", "linux_formats":"appimage", "native_updates":True,
                  "source_revision":"a"*40, "appimage_updates":False,
                  "appimage_capture":False, "source_bundle":False}
        context = {"owner_id":7, "sender_id":7, "private":False, "inputs":inputs}
        root = Path("reserved")
        raw = json.dumps(context)
        with (patch.object(update.notice_source,"owned_source_root",return_value=root),
              patch.object(update.notice_source.S,"read_owned",return_value=raw.encode()) as read,
              patch.object(update.notice_source.platform,"machine",return_value="AMD64")):
            self.assertEqual(update.guard(env, "win32"), raw)
            read.assert_called_once_with(root/"update-context.json",4096,private=True)
            for name in env:
                bad = dict(env); bad.pop(name)
                with self.subTest(missing=name), self.assertRaises((update.Failure,ValueError)):
                    update.guard(bad,"win32")
            for change in ({"private":True}, {"sender_id":8}, {"owner_id":True},
                           {"inputs":inputs|{"platform":"linux"}}, {"inputs":inputs|{"source_bundle":True}},
                           {"inputs":inputs|{"native_updates":False}}, {"inputs":inputs|{"native_updates":"true"}},
                           {"inputs":inputs|{"source_revision":"b"*40}}):
                read.return_value = json.dumps(context | change).encode()
                with self.subTest(change=change), self.assertRaises((update.Failure,ValueError)):
                    update.guard(env | {"MORPHEUS_NATIVE_PACKAGE_CONTEXT":raw},"win32")
            read.return_value = raw.encode()
            for platform in ("darwin","linux"):
                with self.assertRaises(update.Failure): update.guard(env,platform)
            with self.assertRaises(ValueError):
                update.guard(env | {"RUNNER_ENVIRONMENT":"self-hosted"},"win32")

    @patch.object(update.notice_source, "checked")
    def test_installed_update_preflight_verifies_bytes_before_host_dispatch(self, private_check):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            binary = root/"fixture.exe"
            binary.write_bytes(b"synthetic bytes")
            binary.chmod(0o600)
            commands = Mock(root=root, host_context="synthetic-context", failed_command=None)
            with self.assertRaises(update.Failure):
                update.preflight(commands, binary, "a"*64)
            commands.run.assert_not_called()
            commands.run.side_effect = update.Failure()
            commands.failed_command = (root/"private", 84, 0)
            with self.assertRaises(update.Failure):
                update.preflight(commands, binary, update.digest(binary))
            commands.run.assert_called_once_with([binary,"--morpheus-windows-qa-host"],
                environment={update.HOST_CONTEXT:"synthetic-context"},cwd=root,seconds=30)
            private_check.assert_called_with(binary, private=True)
            self.assertEqual(commands.build_substage, "host_digest")
            self.assertEqual(commands.actor_step, "host_digest")
            private_check.side_effect = ValueError("untrusted")
            with self.assertRaises(ValueError):
                update.preflight(commands, binary, update.digest(binary))
            self.assertEqual(commands.run.call_count, 1)

    def test_build_home_longpaths_is_fixed_private_idempotent_and_keeps_ambient_git_disabled(self):
        class HostOS:
            name = "nt"
            def __getattr__(self, name):return getattr(update.os_original, name)
        original_os = update.os
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve();home=root/"isolated"
            inherited={"USERPROFILE":str(root/"original"),"RUNNER_TEMP":str(root),
                       "GIT_CONFIG_GLOBAL":"foreign config", "GIT_CONFIG_COUNT":"2"}
            checked=[]
            def admit(path, **options):checked.append((Path(path),options));return Path(path)
            def private_directory(path, **options):
                Path(path).mkdir(**options);return Path(path)
            with patch.object(update,"os_original",original_os,create=True), \
                    patch.object(update.notice_source,"private_directory",side_effect=private_directory), \
                    patch.object(update,"os",HostOS()), \
                    patch.object(update.notice_source,"checked",side_effect=admit), \
                    patch.object(update.notices,"read_regular",side_effect=lambda path,bound:Path(path).read_bytes()):
                environment=update.private_environment(inherited,home)
                config=home/"home/.gitconfig";identity=config.stat().st_ino
                self.assertEqual(config.read_bytes(),b"[core]\n\tlongpaths = true\n")
                self.assertIn((config,{"private":True}),checked)
                self.assertEqual(checked[:2],[(config.parent,{"directory":True,"private":True}),
                                             (config,{"private":True})])
                self.assertEqual(update.private_environment(inherited,home),environment)
                self.assertEqual(config.stat().st_ino,identity)
                self.assertEqual(environment["GIT_CONFIG_GLOBAL"],original_os.devnull)
                self.assertNotIn("GIT_CONFIG_COUNT",environment)
                self.assertEqual(environment["CARGO_HOME"],str(root/"original/.cargo"))
                self.assertEqual(environment["RUSTUP_HOME"],str(root/"original/.rustup"))
                config.write_bytes(b"foreign credential helper must stay untouched")
                with self.assertRaises(update.Failure):update.private_environment(inherited,home)
                self.assertEqual(config.read_bytes(),b"foreign credential helper must stay untouched")
                with patch.object(update.notice_source,"checked",side_effect=ValueError("unsafe")):
                    with self.assertRaises(ValueError):update.private_environment(inherited,home)
                refused=root/"refused"
                with patch.object(update.notice_source,"checked",side_effect=ValueError("unsafe parent")), \
                        patch.object(update,"write_new") as write:
                    with self.assertRaises(ValueError):update.private_environment(inherited,refused)
                    write.assert_not_called()
                self.assertFalse((refused/"home/.gitconfig").exists())
                with patch.object(update.notice_source,"private_directory",side_effect=ValueError("unsafe directory")), \
                        patch.object(update,"write_new") as write:
                    with self.assertRaises(ValueError):update.private_environment(inherited,root/"alias")
                    write.assert_not_called()

    def test_cargo_build_diagnostic_requires_complete_scanned_owned_log_and_closed_codes(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary).resolve();logs=root/"logs";logs.mkdir();log=logs/"0001.log"
            body=(b"private path and body must not escape: error[E0308]\n"
                  b"fatal error C1083: private header\nerror LNK1104: private lib\n"
                  b"path too long\nNative SDK download request failed\n")
            log.write_bytes(body);log.chmod(0o600)
            commands=types.SimpleNamespace(root=root,logs=logs,cleanup_failed=False,
                build_substage="cargo_build",failed_command=(log,1,len(body)))
            with patch.object(update.notice_source,"checked",side_effect=lambda p,**kw:Path(p)) as admission, \
                    patch.object(update.notices,"read_regular",side_effect=lambda p,bound,**kw:Path(p).read_bytes()):
                facts=update.cargo_failure_diagnostic(commands,"build-old",True)
                self.assertEqual(facts,{"schema":1,"check":"windows_update_cargo_failure","status":1,
                    "error_codes":["C1083","E0308","LNK1104"],"stderr_classes":["checkout","native_sdk"],
                    "private_log_scan_passed":True,"passed":False,"distribution_ready":False})
                admission.assert_called_with(log,private=True)
                self.assertNotIn("private",json.dumps({k:v for k,v in facts.items() if k!="private_log_scan_passed"}))
                for scanned in (False,1):
                    self.assertIsNone(update.cargo_failure_diagnostic(commands,"build-old",scanned))
                for failure in ((root/"0001.log",1,len(body)),(log,True,len(body)),(log,0,len(body)),
                                (log,1,len(body)+1),(log,1,8*1024*1024+1)):
                    commands.failed_command=failure
                    self.assertIsNone(update.cargo_failure_diagnostic(commands,"build-old",True))
                commands.failed_command=(log,1,len(body));commands.cleanup_failed=True
                self.assertIsNone(update.cargo_failure_diagnostic(commands,"build-old",True))
                commands.cleanup_failed=False;commands.build_substage="cargo_packager"
                self.assertIsNone(update.cargo_failure_diagnostic(commands,"build-old",True))
                commands.build_substage="cargo_build"
                self.assertIsNone(update.cargo_failure_diagnostic(commands,"signing",True))
                log.write_bytes(b" ".join(("error[E%04d]" % n).encode() for n in range(17)))
                commands.failed_command=(log,1,log.stat().st_size)
                self.assertIsNone(update.cargo_failure_diagnostic(commands,"build-old",True))

    def test_failed_build_command_metadata_is_retained_only_after_owned_job_close(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary).resolve();commands=update.Commands(root,{})
            log=commands.logs/"0001.log";log.write_bytes(b"error[E0308]")
            job=Mock()
            def closed():self.assertIsNone(commands.failed_command)
            job.close.side_effect=closed
            with patch.object(update.capture,"WindowsJob",return_value=job), \
                    patch.object(commands,"start",return_value=(17,log)),patch.object(commands,"wait",return_value=1):
                with self.assertRaises(update.Failure):commands.run(["never-executed"])
            job.close.assert_called_once_with()
            self.assertEqual(commands.failed_command,(log,1,log.stat().st_size))
            job.close.side_effect=update.Failure()
            with patch.object(update.capture,"WindowsJob",return_value=job), \
                    patch.object(commands,"start",return_value=(17,log)),patch.object(commands,"wait",return_value=1):
                with self.assertRaises(update.Failure):commands.run(["never-executed"])
            self.assertIsNone(commands.failed_command);self.assertTrue(commands.cleanup_failed)

    def test_cargo_diagnostic_is_captured_after_scan_and_published_only_after_owned_cleanup(self):
        class PrivateFailure(Exception):pass
        facts={"schema":1,"check":"windows_update_cargo_failure","status":1,
               "error_codes":["E0308"],"stderr_classes":["other"],"private_log_scan_passed":True,
               "passed":False,"distribution_ready":False}
        for scan_fails,cleanup_fails in ((False,False),(True,False),(False,True)):
            with self.subTest(scan_fails=scan_fails,cleanup_fails=cleanup_fails), tempfile.TemporaryDirectory() as temporary:
                parent=Path(temporary).resolve();workspace=parent/"owned";workspace.mkdir()
                root=workspace/"run";root.mkdir();source=parent/"reviewed"
                manifest=source/"crates/morpheus-app/Cargo.toml";manifest.parent.mkdir(parents=True)
                manifest.write_text('[package]\nversion="0.1.0"\n')
                output=io.StringIO();events=[];failure=PrivateFailure("private-original-error")
                commands=Mock(root=root,cleanup_failed=False,build_substage="unavailable",
                              environment={"RUSTUP_HOME":str(root/"rustup")})
                def run(args,**options):
                    if args[1:]==["packager","--version"]:return b"cargo-packager 0.11.8"
                    self.assertEqual(args[1],"archive")
                    (root/"source.tar").write_bytes(b"synthetic archive not executed")
                    return b""
                commands.run.side_effect=run
                def build(*args):
                    commands.build_substage="cargo_build";events.append("build");raise failure
                def scan(scanner):
                    self.assertEqual(output.getvalue(),"");events.append("scan")
                    if scan_fails:raise PrivateFailure("private-scan-error")
                commands.scan.side_effect=scan
                def diagnostic(*args):
                    self.assertEqual(events,["build","scan"]);self.assertEqual(output.getvalue(),"")
                    events.append("metadata");return facts
                def cleanup(*args,deadline=None):
                    self.assertEqual(output.getvalue(),"");events.append("cleanup")
                    if cleanup_fails:raise PrivateFailure("private-cleanup-error")
                args=types.SimpleNamespace(source=source,gitleaks=parent/"scanner.exe",gitleaks_sha256="b"*64,
                    execute_on_free_hosted_runner=True,native_source_bundle=parent/"bundle",native_source_receipt=parent/"receipt")
                with contextlib.redirect_stderr(output), patch.object(update,"guard"), \
                        patch.object(update,"checked",side_effect=lambda p,**kw:Path(p)), \
                        patch.object(update.revision,"expected_revision",return_value="c"*40), \
                        patch.object(update.revision,"verify_checkout",return_value="c"*40), \
                        patch.object(update,"digest",return_value="b"*64), \
                        patch.object(update,"reserve_workspace",return_value=(workspace,(1,2),root,(3,4))), \
                        patch.object(update,"private_environment",return_value=commands.environment), \
                        patch.object(update,"Commands",return_value=commands),patch.object(update,"build",side_effect=build), \
                        patch.object(update.notice_source,"system_git",return_value=parent/"git.exe"), \
                        patch.object(update.notice_source,"_notice_failure_site",return_value=None), \
                        patch.object(update,"cargo_failure_diagnostic",side_effect=diagnostic) as metadata, \
                        patch.object(update,"absent_registry"),patch.object(update,"remove_owned_workspace",side_effect=cleanup):
                    with self.assertRaises(PrivateFailure) as caught:update.execute(args)
                self.assertEqual(events,["build","scan"]+([] if scan_fails else ["metadata","cleanup"]))
                self.assertNotIn("private-original-error",output.getvalue())
                if scan_fails or cleanup_fails:self.assertEqual(output.getvalue(),"")
                else:
                    self.assertIs(caught.exception,failure)
                    lines=output.getvalue().splitlines();self.assertEqual(len(lines),2)
                    self.assertTrue(lines[0].startswith("MORPHEUS_WINDOWS_UPDATE_FAILURE_DIAGNOSTIC "))
                    self.assertEqual(json.loads(lines[1].removeprefix("MORPHEUS_WINDOWS_UPDATE_CARGO_DIAGNOSTIC ")),facts)
                self.assertEqual(metadata.call_count,0 if scan_fails else 1)

    def test_private_environment_preserves_windows_toolchain_keys_without_forwarding_credentials(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            inherited = {
                "SYSTEMROOT": r"C:\Windows", "PROGRAMFILES": r"C:\Program Files",
                "PROGRAMFILES(X86)": r"C:\Program Files (x86)", "PROGRAMW6432": r"C:\Program Files",
                "VCTOOLSINSTALLDIR": r"C:\VS\VC\Tools", "WINDOWSSDKDIR": r"C:\Windows Kits\10",
                "WINDOWSSDKVERSION": "10.0.26100.0/", "UNIVERSALCRTSDKDIR": r"C:\Windows Kits\10",
                "UCRTVERSION": "10.0.26100.0", "IMAGEOS": "win25", "PATH": r"C:\tools",
            }
            source = inherited | {
                "USERPROFILE": str(root / "original"), "RUNNER_TEMP": str(root),
                "SystemRoot": r"C:\unreviewed", "ImageOS": "unreviewed",
                "GITHUB_TOKEN": "synthetic", "CARGO_REGISTRIES_CRATES_IO_TOKEN": "synthetic",
                "CARGO_PACKAGER_SIGN_PRIVATE_KEY": "synthetic", "HTTPS_PROXY": "synthetic",
                "RUSTC_WRAPPER": "synthetic", "UNREVIEWED_VARIABLE": "synthetic",
            }
            # Ordinary temporary roots model only allocation/ACL boundaries;
            # full read bounds/identity and environment assertions stay real.
            def private_directory(path, **options):
                Path(path).mkdir(**options);return Path(path)
            security=types.SimpleNamespace(private_directory=private_directory,
                path=lambda path,**options:Path(path),
                open_read=lambda path,**options:update.os.open(path,update.os.O_RDONLY
                    | getattr(update.os,"O_BINARY",0) | getattr(update.os,"O_NOINHERIT",0)))
            with patch.object(update.notice_source.S,"windows_security",return_value=security), \
                    patch.object(update.notices,"catalogue",return_value=update.notice_source.S):
                selected = update.private_environment(source, root / "isolated")
            self.assertEqual({key: selected[key] for key in inherited}, inherited)
            for key in source.keys() - inherited.keys() - {"USERPROFILE", "RUNNER_TEMP"}:
                self.assertNotIn(key, selected)
            self.assertEqual(selected["USERPROFILE"], str(root / "isolated/home"))
            self.assertEqual(selected["CARGO_HOME"], str(root / "original/.cargo"))
            self.assertEqual(selected["RUSTUP_HOME"], str(root / "original/.rustup"))
            self.assertEqual(source["USERPROFILE"], str(root / "original"))

    def test_compiled_nonce_proof_is_inert_and_rejects_missing_or_changed_dispatch_instrumentation(self):
        nonce = "a"*32
        identity = {"protocol":2,"product":"io.github.brk275.morpheus","version":"0.1.0-updateqa.1",
                    "arch":"x86_64","persistence":"b"*64}
        image = bytearray(12288)
        image[:2]=b"MZ"; struct.pack_into("<I",image,60,128); image[128:132]=b"PE\0\0"
        struct.pack_into("<HH",image,132,0x8664,2); struct.pack_into("<HH",image,148,240,2)
        struct.pack_into("<H",image,152,0x20B); struct.pack_into("<H",image,220,2)
        metadata = json.dumps(identity,separators=(",",":")).encode()
        proof = update.ENTRY_MAGIC+nonce.encode()
        for offset,name,start,data in ((392,b".mrphupd",4096,metadata),(432,b".mrphqa\0",8192,proof)):
            image[offset:offset+8]=name
            struct.pack_into("<I",image,offset+8,len(data)); struct.pack_into("<II",image,offset+16,4096,start)
            struct.pack_into("<I",image,offset+36,0x40000040); image[start:start+len(data)]=data
        self.assertEqual(update.instrumented_entry(bytes(image),nonce),identity)
        for offset,data in ((432,b".omitted"),(8192,b"changed"),(468,struct.pack("<I",0xC0000040)),
                            (8192+len(proof),b"x")):
            bad = image.copy(); bad[offset:offset+len(data)]=data
            with self.subTest(offset=offset), self.assertRaises((update.Failure,ValueError)):
                update.instrumented_entry(bytes(bad),nonce)
        with self.assertRaises(update.Failure): update.instrumented_entry(bytes(image),"c"*32)

    def test_command_wait_uses_retained_handle_and_checks_private_log_bound_before_observing(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            commands = update.Commands(root,{})
            job = Mock()
            job.kernel.WaitForSingleObject.side_effect = [258,0]
            job.wait.return_value = 9
            with patch.object(update.time,"sleep"):
                self.assertEqual(commands.wait(job,123,1),9)
            self.assertEqual(job.kernel.WaitForSingleObject.call_args_list,
                             [unittest.mock.call(123,0),unittest.mock.call(123,0)])
            job.wait.assert_called_once_with(123,0)
            log = commands.logs / "0001.log"
            with log.open("wb") as stream: stream.truncate(8*1024*1024+1)
            job.reset_mock()
            with self.assertRaises(update.Failure): commands.wait(job,123,1)
            job.kernel.WaitForSingleObject.assert_not_called()

    def test_registry_preflight_observes_both_hives_views_and_never_deletes_foreign_keys(self):
        calls = []
        def absent(hive,name,reserved,access):
            calls.append((hive,name,access)); raise FileNotFoundError()
        registry = types.SimpleNamespace(HKEY_CURRENT_USER=1,HKEY_LOCAL_MACHINE=2,KEY_WOW64_64KEY=0x100,
                                        KEY_WOW64_32KEY=0x200,KEY_READ=0x19,OpenKey=absent)
        with patch.dict(sys.modules,{"winreg":registry}):
            update.absent_registry()
        self.assertEqual(len(calls),8)
        self.assertEqual({(hive,access) for hive,_,access in calls},
                         {(1,0x119),(1,0x219),(2,0x119),(2,0x219)})
        registry.OpenKey = Mock(return_value=object()); registry.CloseKey = Mock()
        with patch.dict(sys.modules,{"winreg":registry}), self.assertRaises(update.Failure):
            update.absent_registry()
        registry.CloseKey.assert_called_once()
        self.assertFalse(hasattr(registry,"DeleteKey"))

    def test_failure_cleanup_uses_actual_recovery_then_terminal_probe_before_genuine_uninstall(self):
        with tempfile.TemporaryDirectory() as temporary:
            case = Path(temporary).resolve(); (case / "installed").mkdir()
            state = case / "installed.morpheus-update"; state.mkdir()
            journal = state / "journal.json"; journal.write_text("synthetic journal")
            old = {"executable_sha256":"a"*64,"identity":{"version":"0.1.0-updateqa.1"}}
            new = {"executable_sha256":"b"*64,"identity":{"version":"0.1.0-updateqa.2"}}
            commands = Mock(cleanup_failed=False); order = []
            def run(args,**kwargs):
                order.append(args[-1])
                if args[-1]=="--morpheus-windows-qa-recover": journal.unlink()
            commands.run.side_effect = run
            with (patch.object(update,"digest",side_effect=lambda path,*args: "c"*64 if path.name=="uninstall.exe" else "a"*64),
                  patch.object(update,"registration"),
                  patch.object(update,"uninstall",side_effect=lambda *args:order.append("uninstall"))):
                update.cleanup_case(commands,case,old,new,"c"*64,{})
            self.assertEqual(order,["--morpheus-windows-qa-recover","--morpheus-windows-qa-cleanup","uninstall"])
            journal.write_text("synthetic journal")
            commands.reset_mock(); commands.run.side_effect=update.Failure()
            with (patch.object(update,"digest",return_value="a"*64), patch.object(update,"registration"),
                  patch.object(update,"uninstall") as uninstall, self.assertRaises(update.Failure)):
                update.cleanup_case(commands,case,old,new,"a"*64,{})
            self.assertEqual(commands.run.call_count,1)
            self.assertTrue(journal.exists())
            uninstall.assert_not_called()
            commands.reset_mock()
            with (patch.object(update,"digest",return_value="foreign"), patch.object(update,"registration"),
                  patch.object(update,"uninstall") as uninstall, self.assertRaises(update.Failure)):
                update.cleanup_case(commands,case,old,new,"a"*64,{})
            commands.run.assert_not_called(); uninstall.assert_not_called()

    def test_failed_job_drain_latches_cleanup_failure_and_prevents_recovery_launch(self):
        with tempfile.TemporaryDirectory() as temporary:
            commands = update.Commands(Path(temporary).resolve(),{})
            job = Mock(); job.close.side_effect = RuntimeError("private cleanup failure")
            with self.assertRaises(RuntimeError): commands.close_job(job)
            self.assertTrue(commands.cleanup_failed)
            with patch.object(update,"digest") as digest, self.assertRaises(update.Failure):
                update.cleanup_case(commands,Path(temporary),{}, {},"uninstaller",{})
            digest.assert_not_called()
        # The compiler route must close/drain helpers before any result read,
        # while ordinary commands still require natural Job exhaustion.
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary).resolve();rustup=root/"rustup"
            cargo=rustup/"toolchains/1.99.0-x86_64-pc-windows-msvc/bin/cargo.exe"
            cargo.parent.mkdir(parents=True);cargo.write_bytes(b"synthetic compiler path")
            commands=update.Commands(root,{"RUSTUP_HOME":str(rustup)})
            exported=root/"old-source";exported.mkdir()
            log=commands.logs/"0001.log";log.write_bytes(b"fixed compiler result")
            kernel=Kernel();kernel.terminated.add(20)
            owned=job_with(kernel);owned.handles=[20];owned.active.side_effect=[1,0]
            original_read=Path.read_bytes
            def read_after_closed(path):
                self.assertIsNone(owned.job)
                self.assertEqual(owned.handles,[])
                self.assertIn(("terminate_job",10),kernel.calls)
                self.assertEqual([call for call in kernel.calls if call[0]=="close"],[("close",20),("close",10)])
                return original_read(path)
            with patch.object(update.capture,"WindowsJob",return_value=owned), \
                    patch.object(commands,"start",return_value=(20,log)) as start, \
                    patch.object(commands,"wait",return_value=0) as waited, \
                    patch.object(commands,"empty",side_effect=AssertionError("compiler helpers need owned release")), \
                    patch.object(update.time,"sleep"),patch.object(Path,"read_bytes",read_after_closed):
                self.assertEqual(commands.compile_app(cargo,exported,root.parent/"t",{}),b"fixed compiler result")
            waited.assert_called_once_with(owned,20,3600)
            self.assertEqual(start.call_args.args[1],[cargo,"build","--release","--locked","-p","morpheus-app","--features","native-calls","--target-dir",root.parent/"t"])
            self.assertEqual(owned.active.call_count,2)
            for outcome in ("timeout","nonzero","close","oversized"):
                with self.subTest(outcome=outcome):
                    log.write_bytes(b"fixed compiler result")
                    failed=Mock()
                    def finish():
                        if outcome=="close":raise RuntimeError("fixed close refusal")
                        if outcome=="oversized":
                            with log.open("r+b") as stream:stream.truncate(8*1024*1024+1)
                    failed.close.side_effect=finish
                    commands.cleanup_failed=False
                    with patch.object(update.capture,"WindowsJob",return_value=failed), \
                            patch.object(commands,"start",return_value=(20,log)), \
                            patch.object(commands,"wait",side_effect=update.Failure() if outcome=="timeout" else None,return_value=101 if outcome=="nonzero" else 0), \
                            patch.object(Path,"read_bytes") as read_result, \
                            self.assertRaises((update.Failure,RuntimeError)):
                        commands.compile_app(cargo,exported,root.parent/"t",{})
                    failed.close.assert_called_once();read_result.assert_not_called()
                    self.assertEqual(commands.cleanup_failed,outcome=="close")
            alias=root/"cargo.exe";alias.write_bytes(b"not the selected compiler")
            with patch.object(update.capture,"WindowsJob") as created,self.assertRaises(update.Failure):
                commands.compile_app(alias,exported,root.parent/"t",{})
            created.assert_not_called()
            for source,target in ((root/"foreign-source",root.parent/"t"),
                                  (root.parent/"old-source",root.parent/"t"),
                                  (exported,root/"foreign-target")):
                with self.subTest(source_scope=source.name,target_scope=target.name), \
                        patch.object(update.capture,"WindowsJob") as created,self.assertRaises(update.Failure):
                    commands.compile_app(cargo,source,target,{})
                created.assert_not_called()

    def test_foreign_registry_fixture_requires_exact_retained_values_before_cleanup(self):
        fixture = update.ManufacturerFixture.__new__(update.ManufacturerFixture)
        fixture.W = Mock(REG_SZ=1,KEY_WOW64_64KEY=0x100,HKEY_CURRENT_USER=1)
        fixture.mode, fixture.name, fixture.value = "foreign-default", "fixed-name", "exact-nonce-value"
        fixture.product, fixture.vendor, fixture.child = 2,3,None
        fixture.W.QueryInfoKey.side_effect=[(1,0,0),(0,1,0)]
        fixture.W.QueryValueEx.return_value=("foreign-unexpected-value",1)
        with self.assertRaises(update.Failure): fixture.finish()
        fixture.W.DeleteValue.assert_not_called(); fixture.W.DeleteKeyEx.assert_not_called()
        self.assertEqual(update.ManufacturerFixture.MODES,
                         {"invalid-signature":"named-values","truncated":"foreign-default","discard":"subkey",
                          "call-exclusion":"vendor-value"})

    def test_actor_plan_verbatim_drive_encoding_refuses_other_namespaces_and_alias_syntax(self):
        self.assertEqual(update.actor_verbatim_drive_path(r"C:\Users\runner\owned\discard"),
                         "\\\\?\\C:\\Users\\runner\\owned\\discard")
        for value in (r"\\server\share\owned", r"\\?\C:\owned", r"\\.\C:\owned",
                      r"C:owned", r"\owned", "C:/owned", "C:\\owned\\..\\other",
                      "C:\\owned\\.\\other", r"C:\owned\\other", "C:\\owned.\\other",
                      "C:\\owned \\other", "C:\\owned:file", "C:\\owned\0file", True):
            with self.subTest(value=value), self.assertRaises(update.Failure):
                update.actor_verbatim_drive_path(value)

    def test_actor_plan_canonicalizes_only_checked_path_kinds_before_immutable_hash_binding(self):
        ordinary = {"root":r"C:\RUNNER~1\owned\discard",
                    "install":r"C:\RUNNER~1\owned\discard\installed",
                    "payload":r"C:\RUNNER~1\owned\new-package\Morpheus.windows-payload-v2.bin"}
        resolved = {name:value.replace("RUNNER~1", "Runner Name") for name,value in ordinary.items()}
        plan = {"schema":1,"nonce":"a"*32,"case":"discard",**ordinary,
                "signature":"fixed-signature","payload_sha256":"b"*64}
        admitted = []
        def checked(value, *, directory=False):
            name = next(name for name,path in ordinary.items() if path == value)
            admitted.append((name,directory))
            result = Mock()
            result.resolve.return_value = resolved[name]
            return result
        with patch.object(update,"Path",side_effect=lambda value:value), \
                patch.object(update,"checked",side_effect=checked):
            encoded = update.actor_plan_windows_paths(plan)
        self.assertEqual(admitted,[("root",True),("install",True),("payload",False)])
        self.assertEqual(plan,{"schema":1,"nonce":"a"*32,"case":"discard",**ordinary,
                               "signature":"fixed-signature","payload_sha256":"b"*64})
        self.assertEqual({name:encoded[name] for name in ordinary},
                         {name:"\\\\?\\"+value for name,value in resolved.items()})
        self.assertEqual({name:value for name,value in encoded.items() if name not in ordinary},
                         {name:value for name,value in plan.items() if name not in ordinary})
        with tempfile.TemporaryDirectory() as temporary:
            case = Path(temporary).resolve()
            base = {"USERPROFILE":str(case/"original"),"RUNNER_TEMP":str(case)}
            # Keep this plan/hash fixture independent of actual Windows DACLs.
            def private_directory(path, **options):
                Path(path).mkdir(**options);return Path(path)
            security=types.SimpleNamespace(private_directory=private_directory,
                path=lambda path,**options:Path(path),
                open_read=lambda path,**options:update.os.open(path,update.os.O_RDONLY
                    | getattr(update.os,"O_BINARY",0) | getattr(update.os,"O_NOINHERIT",0)))
            with patch.object(update.notice_source.S,"windows_security",return_value=security), \
                    patch.object(update.notices,"catalogue",return_value=update.notice_source.S):
                environment = update.actor_environment(case,encoded,base)
            raw = (case/"plan.json").read_bytes()
            self.assertEqual(json.loads(raw),encoded)
            self.assertEqual(environment[update.PLAN_HASH],update.hashlib.sha256(raw).hexdigest())
            with self.assertRaises(FileExistsError):update.actor_environment(case,encoded,base)
        with patch.object(update,"checked",side_effect=update.Failure):
            with self.assertRaises(update.Failure):update.actor_plan_windows_paths(plan)

    def test_plan_is_create_new_hash_bound_and_keeps_signer_credentials_out_of_actor_environment(self):
        with tempfile.TemporaryDirectory() as temporary:
            case = Path(temporary).resolve()
            # No source or fixture credentials are read. The supplied key value
            # is deliberately removed by the closed private environment.
            base = {"USERPROFILE":str(case / "original"),"RUNNER_TEMP":str(case),
                    "CARGO_PACKAGER_SIGN_PRIVATE_KEY":"private fixture key","GITHUB_TOKEN":"private token"}
            plan = {"schema":1,"nonce":"a"*32,"case":"discard"}
            # Keep this plan/hash fixture independent of actual Windows DACLs.
            def private_directory(path, **options):
                Path(path).mkdir(**options);return Path(path)
            security=types.SimpleNamespace(private_directory=private_directory,
                path=lambda path,**options:Path(path),
                open_read=lambda path,**options:update.os.open(path,update.os.O_RDONLY
                    | getattr(update.os,"O_BINARY",0) | getattr(update.os,"O_NOINHERIT",0)))
            with patch.object(update.notice_source.S,"windows_security",return_value=security), \
                    patch.object(update.notices,"catalogue",return_value=update.notice_source.S):
                environment = update.actor_environment(case,plan,base)
            self.assertEqual(environment[update.PLAN_HASH],update.hashlib.sha256((case/"plan.json").read_bytes()).hexdigest())
            self.assertNotIn("CARGO_PACKAGER_SIGN_PRIVATE_KEY",environment)
            self.assertNotIn("GITHUB_TOKEN",environment)
            with self.assertRaises(FileExistsError): update.actor_environment(case,plan,base)


if __name__ == "__main__":
    unittest.main()
