"""reporter: JUnit XML escaping."""


def _reporter():
	import testing.reporter
	return testing.reporter


def test_escape_xml_encodes_non_ascii_unicode_as_utf8():
	escaped = _reporter()._escape_xml(u"café <✓>")
	assert escaped == u"café &lt;✓&gt;".encode("utf-8"), repr(escaped)


def test_escape_xml_keeps_str_for_other_types():
	escape = _reporter()._escape_xml
	assert escape(None) == ""
	assert escape(42) == "42"
	assert escape('a & "b"\x01') == "a &amp; &quot;b&quot;"


def test_junit_xml_with_a_non_ascii_failure_message():
	results = {
		"total": 1, "failed": 1, "errors": 0, "skipped": 0, "duration_ms": 5,
		"modules": [{
			"module": "core.__tests__", "failed": 1, "errors": 0, "skipped": 0,
			"duration_ms": 5,
			"results": [{
				"name": "test_temp", "status": "failed", "duration_ms": 5,
				"message": u"expected 20°C, got 21°C",
				"traceback": u"Traceback: °",
			}],
		}],
	}
	xml = _reporter().to_junit_xml(results)
	assert u"expected 20°C, got 21°C".encode("utf-8") in xml, repr(xml)
