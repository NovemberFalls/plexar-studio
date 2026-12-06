"""pwsh emits private-mode CSI (ESC[?25h show cursor, ESC[?9001h, ESC[?1004h). The tracker's
_ANSI_RE allowed only digits and ';' as CSI parameters, so those codes survived stripping and
the text the state tracker reads kept escape codes at line starts. Found by the Rust port's
Windows CI, 2026-12-06."""
import pty_manager


def strip(s):
    return pty_manager._ANSI_RE.sub("", s)


def test_private_mode_csi_is_stripped():
    raw = "\x1b[?9001h\x1b[?1004h\x1b[?25hPS C:> \x1b[?25lecho hi\r\n\x1b[?25hhi\r\n"
    assert strip(raw) == "PS C:> echo hi\r\nhi\r\n"


def test_ordinary_and_intermediate_csi_still_stripped():
    assert strip("\x1b[1;31mred\x1b[0m \x1b[2 q") == "red "


def test_osc_title_still_stripped():
    assert strip("\x1b]0;title\x07text") == "text"
