# Renders the wallpaper the way "swaybg -m fill" does, as raw BGRx on stdout.
import io, sys, cairo, gi
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf

path, w, h = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
pix = GdkPixbuf.Pixbuf.new_from_file(path).apply_embedded_orientation()
ok, png = pix.save_to_bufferv("png", ["compression"], ["0"])
img = cairo.ImageSurface.create_from_png(io.BytesIO(png))
iw, ih = img.get_width(), img.get_height()
out = cairo.ImageSurface(cairo.FORMAT_RGB24, w, h)
c = cairo.Context(out)
if w / h > iw / ih:
    s = w / iw
    c.scale(s, s)
    c.set_source_surface(img, 0, h / 2 / s - ih / 2)
else:
    s = h / ih
    c.scale(s, s)
    c.set_source_surface(img, w / 2 / s - iw / 2, 0)
c.paint()
out.flush()
sys.stdout.buffer.write(out.get_data())
