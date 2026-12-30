"""Off-screen GLX readback for verify_desktop_acceptance.sh (CHECK_GLX=1).

Run through the acceptance script so its health checks, short timeout and
single-card check apply. This exercises the session's default GLX dispatch
without mapping a window. It does not test presentation or frame pacing.
"""
import os
import sys
from contextlib import ExitStack
from ctypes import (
    CDLL,
    POINTER,
    c_char_p,
    c_float,
    c_int,
    c_ubyte,
    c_uint,
    c_ulong,
    c_void_p,
    pointer,
)

GLX_DRAWABLE_TYPE, GLX_PBUFFER_BIT = 0x8010, 4
GLX_RENDER_TYPE, GLX_RGBA_BIT, GLX_RGBA_TYPE = 0x8011, 1, 0x8014
GLX_PBUFFER_WIDTH, GLX_PBUFFER_HEIGHT = 0x8041, 0x8040
GLX_DOUBLEBUFFER, GLX_RED_SIZE, GLX_GREEN_SIZE, GLX_BLUE_SIZE = 5, 8, 9, 10
GL_VENDOR, GL_RENDERER = 0x1F00, 0x1F01
GL_COLOR_BUFFER_BIT, GL_RGBA, GL_UNSIGNED_BYTE = 0x4000, 0x1908, 0x1401


def bind(lib, name, result, *args):
    fn = getattr(lib, name)
    fn.restype = result
    fn.argtypes = args
    return fn


def probe(x, gl):
    ptr, ints = c_void_p, POINTER(c_int)
    with ExitStack() as done:
        display = bind(x, "XOpenDisplay", ptr, c_char_p)(None)
        if not display:
            raise RuntimeError("cannot open DISPLAY")
        done.callback(bind(x, "XCloseDisplay", c_int, ptr), display)
        screen = bind(x, "XDefaultScreen", c_int, ptr)(display)
        choose = bind(gl, "glXChooseFBConfig", POINTER(ptr), ptr, c_int, ints, ints)
        attrs = (c_int * 13)(GLX_DRAWABLE_TYPE, GLX_PBUFFER_BIT, GLX_RENDER_TYPE, GLX_RGBA_BIT,
                             GLX_DOUBLEBUFFER, 0, GLX_RED_SIZE, 8, GLX_GREEN_SIZE, 8, GLX_BLUE_SIZE, 8, 0)
        count = pointer(c_int())
        configs = choose(display, screen, attrs, count)
        if configs:
            done.callback(bind(x, "XFree", c_int, ptr), configs)
        if not configs or count[0] < 1:
            raise RuntimeError("no GLX pbuffer configuration")
        config = configs[0]
        dimensions = (c_int * 5)(GLX_PBUFFER_WIDTH, 1, GLX_PBUFFER_HEIGHT, 1, 0)
        drawable = bind(gl, "glXCreatePbuffer", c_ulong, ptr, ptr, ints)(display, config, dimensions)
        if not drawable:
            raise RuntimeError("cannot allocate GLX pbuffer")
        done.callback(bind(gl, "glXDestroyPbuffer", None, ptr, c_ulong), display, drawable)
        create = bind(gl, "glXCreateNewContext", ptr, ptr, ptr, c_int, ptr, c_int)
        context = create(display, config, GLX_RGBA_TYPE, None, 1)
        if not context:
            raise RuntimeError("cannot create GLX context")
        done.callback(bind(gl, "glXDestroyContext", None, ptr, ptr), display, context)
        if not bind(gl, "glXIsDirect", c_int, ptr, ptr)(display, context):
            raise RuntimeError("indirect GLX context")
        current = bind(gl, "glXMakeContextCurrent", c_int, ptr, c_ulong, c_ulong, ptr)
        if not current(display, drawable, drawable, context):
            raise RuntimeError("cannot bind GLX pbuffer")
        done.callback(current, display, 0, 0, None)

        clear_color = bind(gl, "glClearColor", None, c_float, c_float, c_float, c_float)
        clear = bind(gl, "glClear", None, c_uint)
        read = bind(gl, "glReadPixels", None, c_int, c_int, c_int, c_int, c_uint, c_uint, ptr)
        error = bind(gl, "glGetError", c_uint)
        # Isolate each channel so a red/blue swap cannot pass readback.
        for color in ((0, 1, 0, 1), (1, 0, 0, 1), (0, 0, 1, 1)):
            clear_color(*color)
            clear(GL_COLOR_BUFFER_BIT)
            pixel = (c_ubyte * 4)()
            read(0, 0, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixel)
            status = error()
            if status:
                raise RuntimeError(f"OpenGL error after GLX readback: {status:#x}")
            if list(pixel) != [v * 255 for v in color]:
                raise RuntimeError(f"GLX pixel mismatch for {color}: {list(pixel)}")
        string = bind(gl, "glGetString", c_char_p, c_uint)
        vendor, renderer = string(GL_VENDOR), string(GL_RENDERER)
        if vendor != b"NVIDIA Corporation" or not renderer:
            raise RuntimeError(f"expected NVIDIA GLX, got vendor={vendor!r} renderer={renderer!r}")
        return renderer.decode("utf-8", "replace")


if __name__ == "__main__":
    if not os.environ.get("DISPLAY"):
        sys.exit("CHECK_GLX=1 needs DISPLAY from the desktop session")
    try:
        print(probe(CDLL("libX11.so.6"), CDLL("libGL.so.1")))
    except (OSError, AttributeError, RuntimeError) as exc:
        sys.exit(str(exc))
