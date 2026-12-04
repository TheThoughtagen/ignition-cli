"""The testing/run WebDev route: a thin body-to-runner adapter."""

import os
import sys
import types

MIXED = "suite.mixed.__tests__"
ROUTE = os.path.join(
	os.path.dirname(os.path.abspath(__file__)), "..",
	"com.inductiveautomation.webdev", "resources", "testing", "run", "doPost.py")


class _Response(object):
	def __init__(self):
		self.status = 200

	def setStatus(self, status):
		self.status = status


def _post(body, project="Suite", params=None):
	"""POST to the route as deployed into `project` (the deploy-time
	marker substitution ign performs)."""
	namespace = {"system": sys.modules["system"]}
	source = open(ROUTE).read().replace("__IGN_CLI_PROJECT__", project)
	exec compile(source, ROUTE, "exec") in namespace
	response = _Response()
	answer = namespace["doPost"]({"data": body, "params": params or {}, "servletResponse": response}, None)
	return response.status, answer


def _recorder():
	recorder = types.ModuleType("harness_calls")
	recorder.calls = []
	sys.modules["harness_calls"] = recorder
	return recorder


def test_discover_never_runs():
	recorder = _recorder()
	status, answer = _post({"discover": True, "module": MIXED})
	assert status == 200
	assert answer["json"]["discovered_modules"] == [
		"suite.badsetup.__tests__", "suite.flow_e2e.__tests__", MIXED]
	assert answer["json"]["count"] == 3
	assert answer["json"]["framework_version"] == "2.0.1"
	assert recorder.calls == []


def test_discover_include_inherited():
	status, answer = _post({"discover": True, "include_inherited": True}, project="Child")
	assert answer["json"]["discovered_modules"] == [
		"child.__tests__", "pkg.__tests__", "shared.__tests__"]


def test_test_without_module_is_400():
	status, answer = _post({"test": "test_pass"})
	assert status == 400
	assert answer["json"]["error"] == "test requires module"


def test_red_module_run_is_207():
	status, answer = _post({"module": MIXED})
	assert status == 207
	assert answer["json"]["framework_version"] == "2.0.1"
	assert answer["json"]["modules"][0]["module"] == MIXED


def test_green_single_test_is_200():
	status, answer = _post({"module": MIXED, "test": "test_pass"})
	assert status == 200
	assert answer["json"]["passed"] == 1


def test_mode_and_exclude_ride_through():
	status, answer = _post({"mode": "unit", "exclude": ["suite.mixed"]})
	assert [m["module"] for m in answer["json"]["modules"]] == ["suite.badsetup.__tests__"]


def test_body_cannot_pick_another_project():
	status, answer = _post({"discover": True, "project": "Other"})
	assert answer["json"]["discovered_modules"] == [
		"suite.badsetup.__tests__", "suite.flow_e2e.__tests__", MIXED]


def test_string_exclude_is_one_prefix_not_characters():
	status, answer = _post({"exclude": "suite.mixed"})
	modules = [m["module"] for m in answer["json"]["modules"]]
	assert MIXED not in modules
	assert "suite.badsetup.__tests__" in modules


def test_non_string_selector_is_400():
	for body in ({"package": 5}, {"module": ["a"]}, {"test": {"x": 1}}, {"exclude": 7}):
		status, answer = _post(body)
		assert status == 400, (body, status, answer)


def test_falsey_invalid_selector_is_400_not_dropped():
	for body in ({"module": []}, {"exclude": 0}, {"package": []}, {"test": 0, "module": MIXED}):
		status, answer = _post(body)
		assert status == 400, (body, status, answer)


def test_body_include_inherited_false_overrides_query():
	status, answer = _post({"discover": True, "include_inherited": False}, project="Child",
	                       params={"include_inherited": "true"})
	assert answer["json"]["discovered_modules"] == ["child.__tests__", "shared.__tests__"]


def test_unknown_test_selector_is_400():
	status, answer = _post({"module": MIXED, "test": "test_nope"})
	assert status == 400, (status, answer)
	assert MIXED not in sys.modules
