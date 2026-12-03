"""discover(project, include_inherited): project-scoped discovery."""


def _discover(*args):
	import testing.runner
	return testing.runner.discover(*args)


def test_own_only():
	assert _discover("Child") == ["child.__tests__", "shared.__tests__"]


def test_inherited():
	assert _discover("Child", True) == [
		"child.__tests__", "pkg.__tests__", "shared.__tests__"]


def test_never_other_projects():
	for found in (_discover("Child"), _discover("Child", True)):
		assert "other.__tests__" not in found


def test_missing_parent():
	assert _discover("Orphan", True) == ["orphan.__tests__"]


def test_cycle_terminates():
	assert _discover("CycA", True) == ["cyca.__tests__", "cycb.__tests__"]


def test_legacy_layout():
	assert _discover("Legacy") == ["pkg.__TESTS__"]


def test_project_required():
	try:
		_discover("")
	except ValueError:
		return
	raise AssertionError("expected ValueError for an empty project")


def test_framework_version():
	import testing.runner
	assert testing.runner.FRAMEWORK_VERSION == "2.0.0"


def test_shadowed_module_resolves_to_child():
	import testing.runner
	bases = testing.runner._script_bases(
		testing.runner._project_chain("Child", True))
	assert "/Child/" in bases[0].replace("\\", "/")
	assert "/Parent/" in bases[1].replace("\\", "/")


def test_traversal_project_name_refused():
	for name in ("../Child", "Child/../Other", "..", "a\\b"):
		try:
			_discover(name)
		except ValueError:
			continue
		raise AssertionError("expected ValueError for %r" % name)
