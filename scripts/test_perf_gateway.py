"""Pure framing/fixture regressions for the optional loopback benchmark."""
import unittest

import perf_gateway


class FramingTests(unittest.TestCase):
    def test_multiple_http_chunks_are_decoded_without_framing_bytes(self):
        wire = b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"
        self.assertEqual(perf_gateway.decode_wire("Transfer-Encoding: chunked", wire),
                         [b"abc", b"de"])

    def test_fixed_length_body_is_not_treated_as_chunked(self):
        self.assertEqual(perf_gateway.decode_wire("Content-Length: 3", b"abc"), [b"abc"])

    def test_chunk_extensions_are_accepted(self):
        self.assertEqual(perf_gateway.decode_wire("Transfer-Encoding: chunked",
                         b"3;x=y\r\nabc\r\n0\r\n\r\n"), [b"abc"])

    def test_missing_chunk_delimiter_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "Malformed HTTP chunk"):
            perf_gateway.decode_wire("Transfer-Encoding: chunked", b"3\r\nabcXX0\r\n\r\n")

    def test_unexpected_trailers_are_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "Unexpected HTTP trailers"):
            perf_gateway.decode_wire("Transfer-Encoding: chunked", b"0\r\nx-test: value\r\n\r\n")

    def test_fixture_token_count_and_terminal_markers(self):
        small, burst, reply = perf_gateway.fixtures(3)
        self.assertEqual(small.count(b"event: "), 7)
        self.assertEqual(burst.count(b'"text":"hello "'), 3)
        self.assertTrue(burst.endswith(b'"type":"message_stop"}\n\n'))
        self.assertIn(b'"hello world"', reply)


if __name__ == "__main__":
    unittest.main()
