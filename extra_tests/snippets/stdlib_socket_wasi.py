# WASI without a socket engine must expose the type but not a fake socket.
import sys

if sys.platform == "wasi":
    import _socket
    import errno
    import socket

    assert not socket.has_ipv6
    raw = _socket.socket.__new__(_socket.socket)
    assert (raw.family, raw.type, raw.proto, raw.fileno()) == (0, 0, 0, -1)
    for construct in (
        lambda: socket.socket(),
        lambda: socket.socket(socket.AF_INET, socket.SOCK_STREAM),
        lambda: socket.socket(socket.AF_INET6, socket.SOCK_STREAM),
        lambda: socket.socket(family=socket.AF_INET, type=socket.SOCK_DGRAM),
        lambda: socket.socket(fileno=None),
    ):
        try:
            construct()
        except OSError as exc:
            assert exc.errno == errno.ENOTSUP
        else:
            raise AssertionError("unsupported socket constructor succeeded")
    try:
        socket.socket(fileno=-1)
    except ValueError as exc:
        assert str(exc) == "negative file descriptor"
    else:
        raise AssertionError("negative descriptor accepted")
    from test.support import socket_helper

    assert not socket_helper.IPV6_ENABLED

    # Lower-level WASI hostname retrieval does not open a socket.
    events = []

    def audit(event, args):
        if event == "socket.gethostname":
            events.append(args)

    sys.addaudithook(audit)
    hostname = socket.gethostname()
    assert isinstance(hostname, str) and hostname
    assert socket.gethostname() == hostname
    assert events == [(), ()]
