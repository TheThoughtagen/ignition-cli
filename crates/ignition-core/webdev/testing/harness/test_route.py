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


def _post(body):
	namespace = {"system": sys.modules["system"]}
	exec compile(open(ROUTE).read(), ROUTE, "exec") in namespace
	response = _Response()
	answer = namespace["doPost"]({"data": body, "params": {}, "servletResponse": response}, None)
	return response.status, answer


def _recorder():
	recorder = types.ModuleType("harness_calls")
	recorder.calls = []
	sys.modules["harness_calls"] = recorder
	return recorder


def test_discover_never_runs():
	recorder = _recorder()
	status, answer = _post({"discover": True, "module": MIXED, "project": "Suite"})
	assert status == 200
	assert answer["json"]["discovered_modules"] == [
		"suite.badsetup.__tests__", "suite.flow_e2e.__tests__", MIXED]
	assert answer["json"]["count"] == 3
	assert answer["json"]["framework_version"] == "2.0.0"
	assert recorder.calls == []


def test_discover_include_inherited():
	status, answer = _post({"discover": True, "project": "Child", "include_inherited": True})
	assert answer["json"]["discovered_modules"] == [
		"child.__tests__", "pkg.__tests__", "shared.__tests__"]


def test_test_without_module_is_400():
	status, answer = _post({"project": "Suite", "test": "test_pass"})
	assert status == 400
	assert answer["json"]["error"] == "test requires module"


def test_red_module_run_is_207():
	status, answer = _post({"project": "Suite", "module": MIXED})
	assert status == 207
	assert answer["json"]["framework_version"] == "2.0.0"
	assert answer["json"]["modules"][0]["module"] == MIXED


def test_green_single_test_is_200():
	status, answer = _post({"project": "Suite", "module": MIXED, "test": "test_pass"})
	assert status == 200
	assert answer["json"]["passed"] == 1


def test_mode_and_exclude_ride_through():
	status, answer = _post({"project": "Suite", "mode": "unit", "exclude": ["suite.mixed"]})
	assert [m["module"] for m in answer["json"]["modules"]] == ["suite.badsetup.__tests__"]
