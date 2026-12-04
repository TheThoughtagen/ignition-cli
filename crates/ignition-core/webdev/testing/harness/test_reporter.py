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


def test_escape_xml_drops_non_xml_unicode_characters():
	escape = _reporter()._escape_xml
	assert escape(u"a\uffffb\ufffec\x01d") == "abcd", repr(escape(u"a\uffffb\ufffec\x01d"))
	assert escape(u"\u6e2c\u8a66") == u"\u6e2c\u8a66".encode("utf-8")


def _skip_results(reason):
	return {
		"total": 1, "failed": 0, "errors": 0, "skipped": 1, "duration_ms": 0,
		"modules": [{
			"module": u"core.\u6e2c.__tests__", "failed": 0, "errors": 0,
			"skipped": 1, "duration_ms": 0,
			"results": [{
				"name": "test_later", "status": "skipped", "duration_ms": 0,
				"message": reason, "traceback": None,
			}],
		}],
	}


def _parse_xml(xml):
	"""Parse a JUnit document (UTF-8 bytes) with Java's XML parser."""
	import jarray
	from java.io import ByteArrayInputStream
	from javax.xml.parsers import DocumentBuilderFactory
	data = jarray.array([ord(c) - 256 if ord(c) > 127 else ord(c) for c in xml], "b")
	builder = DocumentBuilderFactory.newInstance().newDocumentBuilder()
	return builder.parse(ByteArrayInputStream(data))


def test_junit_xml_with_a_non_ascii_skip_reason_is_well_formed():
	reason = u"\u6e2c\u8a66 waits on PLC \uffff\ufffe\x07"
	document = _parse_xml(_reporter().to_junit_xml(_skip_results(reason)))
	skipped = document.getElementsByTagName("skipped")
	assert skipped.getLength() == 1
	assert skipped.item(0).getAttribute("message") == u"\u6e2c\u8a66 waits on PLC ", \
		repr(skipped.item(0).getAttribute("message"))
	suite = document.getElementsByTagName("testsuite").item(0)
	assert suite.getAttribute("name") == u"core.\u6e2c.__tests__"


EMPTY_RUN = {"total": 0, "passed": 0, "failed": 0, "skipped": 0, "errors": 0,
             "duration_ms": 0, "modules": []}


def test_console_with_no_modules_lists_no_module():
	text = _reporter().to_console(EMPTY_RUN)
	assert "unknown" not in text, text
	assert "Total: 0" in text


def test_junit_xml_with_no_modules_has_no_testsuite():
	xml = _reporter().to_junit_xml(EMPTY_RUN)
	assert "<testsuite " not in xml, xml
	assert _parse_xml(xml).getElementsByTagName("testsuite").getLength() == 0


def test_single_module_result_still_formats():
	module = _skip_results(u"later")["modules"][0]
	assert u"core.\u6e2c.__tests__".encode("utf-8") in _reporter().to_junit_xml(module)
	assert "test_later" in _reporter().to_console(module)
