"""run(): the single entry point."""

import os
import shutil
import sys
import types

MIXED = "suite.mixed.__tests__"


def _runner():
	import testing.runner
	return testing.runner


def _recorder():
	recorder = types.ModuleType("harness_calls")
	recorder.calls = []
	sys.modules["harness_calls"] = recorder
	return recorder


def _by_name(module_result):
	return dict((r["name"], r) for r in module_result["results"])


def _write(path, text):
	handle = open(path, "w")
	try:
		handle.write(text)
	finally:
		handle.close()


def _raises_value_error(**kwargs):
	try:
		_runner().run("Suite", **kwargs)
	except ValueError:
		return True
	return False


def test_counts():
	result = _runner().run("Suite", module=MIXED)
	assert result["passed"] == 2, result
	assert result["failed"] == 1
	assert result["errors"] == 1
	assert result["skipped"] == 1
	assert result["total"] == 5
	assert result["framework_version"] == "2.0.1"
	assert [m["module"] for m in result["modules"]] == [MIXED]


def test_unit_mode_skips_integration_fn():
	result = _runner().run("Suite", module=MIXED, mode="unit")
	entry = _by_name(result["modules"][0])["test_integration_db"]
	assert entry["status"] == "skipped"
	assert entry["message"] == "integration test skipped in unit mode"


def test_unit_mode_skips_e2e_module():
	unit = [m["module"] for m in _runner().run("Suite", mode="unit")["modules"]]
	full = [m["module"] for m in _runner().run("Suite")["modules"]]
	assert "suite.flow_e2e.__tests__" not in unit
	assert "suite.flow_e2e.__tests__" in full


def test_single_test():
	recorder = _recorder()
	result = _runner().run("Suite", module=MIXED, test="test_pass")
	assert [r["name"] for r in result["modules"][0]["results"]] == ["test_pass"]
	assert recorder.calls == ["setup", "test_pass", "teardown"]


def test_unknown_single_test_is_refused():
	assert _raises_value_error(module=MIXED, test="test_nope")
	assert MIXED not in sys.modules


def test_test_requires_module():
	assert _raises_value_error(test="test_pass")


def test_module_and_package_exclusive():
	assert _raises_value_error(module=MIXED, package="suite")


def test_bad_mode_refused():
	assert _raises_value_error(mode="fast")


def test_package_filter():
	modules = [m["module"] for m in _runner().run("Suite", package="suite.mixed")["modules"]]
	assert modules == [MIXED]


def test_exclude():
	modules = [m["module"] for m in _runner().run("Suite", exclude=["suite.mixed"])["modules"]]
	assert MIXED not in modules
	assert "suite.badsetup.__tests__" in modules


def test_setup_failure_reported():
	result = _runner().run("Suite", module="suite.badsetup.__tests__")
	assert result["modules"][0]["results"][0]["name"] == "(setup)"
	assert result["errors"] == 1


def test_progress_callback():
	seen = []
	result = _runner().run("Suite", on_module_done=lambda m: seen.append(m["module"]))
	assert seen == [m["module"] for m in result["modules"]]
	assert seen == sorted(seen)
	assert len(seen) == 3


def test_import_error_then_fixed():
	projects = os.path.join(os.environ["IGN_TESTING_DATA_DIR"], "projects")
	scratch = os.path.join(projects, "Scratch")
	module_dir = os.path.join(scratch, "ignition", "script-python", "resources", "scratch", "__tests__")
	try:
		os.makedirs(module_dir)
		_write(os.path.join(scratch, "project.json"), '{"title": "Scratch"}\n')
		code = os.path.join(module_dir, "code.py")
		_write(code, "raise RuntimeError('half-written')\n")
		first = _runner().run("Scratch")
		assert first["modules"][0]["results"][0]["name"] == "(module import)"
		_write(code,
			"from testing.decorators import test\n\n@test\ndef test_ok():\n\tpass\n")
		second = _runner().run("Scratch")
		assert second["passed"] == 1, second
		assert "scratch.__tests__" not in sys.modules
	finally:
		shutil.rmtree(scratch, ignore_errors=True)


def test_module_must_be_a_discovered_test_module():
	assert _raises_value_error(module="testing.runner")
	assert _raises_value_error(module="other.__tests__")


def test_package_matching_nothing_is_refused():
	assert _raises_value_error(package="suite.nothing_here")


def test_module_removed_by_unit_mode_is_refused():
	assert _raises_value_error(module="suite.flow_e2e.__tests__", mode="unit")


def test_module_removed_by_exclude_is_refused():
	assert _raises_value_error(module=MIXED, exclude=["suite.mixed"])


def _project(name, modules):
	"""Write a throwaway project: {dotted __tests__ module: source}.
	Returns its directory; the caller removes it."""
	projects = os.path.join(os.environ["IGN_TESTING_DATA_DIR"], "projects")
	root = os.path.join(projects, name)
	_write_tree(root, "project.json", '{"title": "%s"}\n' % name)
	for module_path, source in modules.items():
		rel = os.path.join("ignition", "script-python", "resources",
		                   *(module_path.split(".") + ["code.py"]))
		_write_tree(root, rel, source)
	return root


def _write_tree(root, rel, text):
	path = os.path.join(root, rel)
	if not os.path.isdir(os.path.dirname(path)):
		os.makedirs(os.path.dirname(path))
	_write(path, text)


PASSING = "from testing.decorators import test\n\n@test\ndef test_ok():\n\tpass\n"


def test_package_and_exclude_match_whole_components():
	root = _project("Prefix", {
		"core.math.__tests__": PASSING,
		"core.math.inner.__tests__": PASSING,
		"core.maths.__tests__": PASSING,
	})
	try:
		run = _runner().run
		selected = [m["module"] for m in run("Prefix", package="core.math")["modules"]]
		assert selected == ["core.math.__tests__", "core.math.inner.__tests__"], selected
		kept = [m["module"] for m in run("Prefix", exclude=["core.math"])["modules"]]
		assert kept == ["core.maths.__tests__"], kept
	finally:
		shutil.rmtree(root, ignore_errors=True)


def test_is_e2e_module_rule():
	is_e2e = _runner()._is_e2e_module
	for path in ("e2e.__tests__", "core.e2e.__tests__", "core.e2e.inner.__tests__",
	             "child.flow_e2e.__tests__", "flow_e2e.__tests__", "e2e.__TESTS__",
	             "suite.flow_e2e.__tests__"):
		assert is_e2e(path), path
	for path in ("core.__tests__", "core.e2etools.__tests__", "core.mye2e.__tests__",
	             "core.e2e_tools.__tests__", "suite.mixed.__tests__"):
		assert not is_e2e(path), path


JAVA_RAISING = """\
import sys
from java.lang import IllegalArgumentException, IllegalStateException
from testing.decorators import test, setup, teardown, expected_error


def _record(event):
	recorder = sys.modules.get("harness_calls")
	if recorder is not None:
		recorder.calls.append(event)


@teardown
def after():
	_record("teardown")
	raise IllegalStateException("teardown blew up")


@test
def test_a_java_error():
	raise IllegalArgumentException("bad arg")


@expected_error(IllegalArgumentException)
@test
def test_b_expected_java_error():
	raise IllegalArgumentException("wanted")


@expected_error(ValueError)
@test
def test_c_other_java_error():
	raise IllegalArgumentException("not a ValueError")


@test
def test_d_after():
	_record("test_d_after")
"""

JAVA_SETUP = """\
from java.lang import IllegalStateException
from testing.decorators import test, setup


@setup
def before():
	raise IllegalStateException("setup blew up")


@test
def test_never():
	pass
"""


def test_java_exceptions_are_reported_and_the_run_continues():
	recorder = _recorder()
	root = _project("Javaland", {
		"j.raising.__tests__": JAVA_RAISING,
		"j.setup.__tests__": JAVA_SETUP,
		"j.zafter.__tests__": PASSING,
	})
	try:
		result = _runner().run("Javaland")
	finally:
		shutil.rmtree(root, ignore_errors=True)
	modules = dict((m["module"], m) for m in result["modules"])
	assert sorted(modules) == ["j.raising.__tests__", "j.setup.__tests__",
	                           "j.zafter.__tests__"], sorted(modules)
	raising = _by_name(modules["j.raising.__tests__"])
	assert raising["test_a_java_error"]["status"] == "error", raising
	assert "bad arg" in raising["test_a_java_error"]["message"]
	assert raising["test_b_expected_java_error"]["status"] == "passed"
	assert raising["test_c_other_java_error"]["status"] == "error"
	assert raising["test_d_after"]["status"] == "passed"
	assert raising["(teardown)"]["status"] == "error"
	assert "teardown blew up" in raising["(teardown)"]["message"]
	assert recorder.calls == ["test_d_after", "teardown"], recorder.calls
	setup = modules["j.setup.__tests__"]["results"]
	assert setup[0]["name"] == "(setup)" and setup[0]["status"] == "error"
	assert "setup blew up" in setup[0]["message"]
	assert modules["j.zafter.__tests__"]["passed"] == 1
	assert result["passed"] == 3, result
	assert result["errors"] == 4, result


def test_java_exception_on_import_is_reported():
	root = _project("Javaimport", {
		"ji.__tests__": "from java.lang import IllegalStateException\n"
		                "raise IllegalStateException('import blew up')\n",
		"jz.__tests__": PASSING,
	})
	try:
		result = _runner().run("Javaimport")
	finally:
		shutil.rmtree(root, ignore_errors=True)
	first = result["modules"][0]
	assert first["results"][0]["name"] == "(module import)", first
	assert "import blew up" in first["results"][0]["message"]
	assert result["passed"] == 1


FOREIGN = """\
from testing.decorators import test

@test
def test_foreign():
	pass
"""


def _foreign_module(module_path, bases):
	"""A module as another run would have left it in sys.modules."""
	module = types.ModuleType(module_path)
	exec FOREIGN in module.__dict__
	module.__ign_testing_bases__ = tuple(bases)
	sys.modules[module_path] = module
	return module


def test_overlapping_run_never_reuses_another_chains_module():
	runner = _runner()
	parent_bases = runner._script_bases(runner._project_chain("Parent"))
	_foreign_module("shared.__tests__", parent_bases)
	try:
		result = runner.run("Child", module="shared.__tests__")
	finally:
		sys.modules.pop("shared.__tests__", None)
	names = [r["name"] for r in result["modules"][0]["results"]]
	assert names == ["test_ok"], names


def test_overlap_with_parent_package_present_never_reuses_another_chains_module():
	# With the parent package in sys.modules, a native __import__ returns the
	# cached submodule directly; the chain check must still apply to it.
	runner = _runner()
	parent_bases = runner._script_bases(runner._project_chain("Parent"))
	package = types.ModuleType("shared")
	package.__path__ = []
	sys.modules["shared"] = package
	package.__tests__ = _foreign_module("shared.__tests__", parent_bases)
	try:
		result = runner.run("Child", module="shared.__tests__")
	finally:
		sys.modules.pop("shared.__tests__", None)
		sys.modules.pop("shared", None)
	names = [r["name"] for r in result["modules"][0]["results"]]
	assert names == ["test_ok"], names


def test_untagged_sys_modules_entry_is_not_reused():
	_foreign_module("shared.__tests__", [])
	del sys.modules["shared.__tests__"].__ign_testing_bases__
	try:
		result = _runner().run("Child", module="shared.__tests__")
	finally:
		sys.modules.pop("shared.__tests__", None)
	names = [r["name"] for r in result["modules"][0]["results"]]
	assert names == ["test_ok"], names


def test_same_chain_module_is_reused():
	runner = _runner()
	child_bases = runner._script_bases(runner._project_chain("Child"))
	_foreign_module("shared.__tests__", child_bases)
	try:
		result = runner.run("Child", module="shared.__tests__")
	finally:
		sys.modules.pop("shared.__tests__", None)
	names = [r["name"] for r in result["modules"][0]["results"]]
	assert names == ["test_foreign"], names


NATIVE_BODY_IMPORT_ERROR = """\
import sys
sys.modules["harness_calls"].calls.append("executed")
import no_such_module_for_ign_testing
"""


def test_import_error_inside_a_natively_located_module_is_not_re_executed():
	# The module is natively importable (on sys.path) AND on disk for the
	# fallback. Its body raises ImportError: that is the module failing,
	# not the module missing, so the body must run exactly once.
	import tempfile
	recorder = _recorder()
	path_root = tempfile.mkdtemp()
	package = os.path.join(path_root, "natpkg")
	os.makedirs(package)
	_write(os.path.join(package, "__init__.py"), "")
	_write(os.path.join(package, "__tests__.py"), NATIVE_BODY_IMPORT_ERROR)
	root = _project("Native", {"natpkg.__tests__": NATIVE_BODY_IMPORT_ERROR})
	sys.path.insert(0, path_root)
	try:
		result = _runner().run("Native")
	finally:
		sys.path.remove(path_root)
		for name in ("natpkg.__tests__", "natpkg"):
			sys.modules.pop(name, None)
		shutil.rmtree(root, ignore_errors=True)
		shutil.rmtree(path_root, ignore_errors=True)
	assert recorder.calls == ["executed"], recorder.calls
	entry = result["modules"][0]["results"][0]
	assert entry["name"] == "(module import)", entry
	assert "no_such_module_for_ign_testing" in entry["message"], entry


UNPRINTABLE = """\
from testing.decorators import test, setup, teardown


class Unprintable(Exception):
	def __str__(self):
		raise RuntimeError("__str__ blew up")


class UnprintableAssertion(AssertionError):
	def __str__(self):
		raise RuntimeError("__str__ blew up")


@test
def test_a_error():
	raise Unprintable()


@test
def test_b_failure():
	raise UnprintableAssertion()


@test
def test_c_after():
	pass


@teardown
def after():
	raise Unprintable()
"""

UNPRINTABLE_SETUP = """\
from testing.decorators import test, setup


class Unprintable(Exception):
	def __str__(self):
		raise RuntimeError("__str__ blew up")


@setup
def before():
	raise Unprintable()


@test
def test_never():
	pass
"""

UNPRINTABLE_IMPORT = """\
class Unprintable(Exception):
	def __str__(self):
		raise RuntimeError("__str__ blew up")


raise Unprintable()
"""


def test_unprintable_exceptions_are_reported_and_the_run_continues():
	root = _project("Unprintable", {
		"u.body.__tests__": UNPRINTABLE,
		"u.import.__tests__": UNPRINTABLE_IMPORT,
		"u.setup.__tests__": UNPRINTABLE_SETUP,
		"u.zafter.__tests__": PASSING,
	})
	try:
		result = _runner().run("Unprintable")
	finally:
		shutil.rmtree(root, ignore_errors=True)
	modules = dict((m["module"], m) for m in result["modules"])
	assert len(modules) == 4, sorted(modules)
	body = _by_name(modules["u.body.__tests__"])
	assert body["test_a_error"]["status"] == "error", body
	assert "Unprintable" in body["test_a_error"]["message"], body
	assert body["test_b_failure"]["status"] == "failed", body
	assert "UnprintableAssertion" in body["test_b_failure"]["message"], body
	assert body["test_c_after"]["status"] == "passed"
	assert body["(teardown)"]["status"] == "error"
	assert "Unprintable" in body["(teardown)"]["message"]
	imported = modules["u.import.__tests__"]["results"][0]
	assert imported["name"] == "(module import)" and imported["status"] == "error"
	assert "Unprintable" in imported["message"], imported
	setup = modules["u.setup.__tests__"]["results"][0]
	assert setup["name"] == "(setup)" and "Unprintable" in setup["message"], setup
	assert modules["u.zafter.__tests__"]["passed"] == 1
	for module in result["modules"]:
		for entry in module["results"]:
			assert isinstance(entry["message"], basestring) or entry["message"] is None
