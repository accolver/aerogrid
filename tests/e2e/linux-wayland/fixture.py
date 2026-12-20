"""Two distinct, resizable native Wayland surfaces with identical initial sizes."""
import os
import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

windows = []
for index in range(2):
    window = Gtk.Window(title=f"AeroGridFixture-{index}")
    window.set_default_size(360, 240)
    if os.environ.get("AEROGRID_GESTURES") == "1":
        window.set_titlebar(Gtk.HeaderBar(title=window.get_title()))
    else:
        window.set_decorated(False)
    window.show_all()
    windows.append(window)
Gtk.main()
