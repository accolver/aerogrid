"""Native Wayland surfaces, optionally one process's share of 50 GTK editors."""
import os
import sys
import gi
from gi.repository import GLib

loaded = os.environ.get("AEROGRID_BUDGETS") in ("loaded", "loaded-live")
indices = range(2)
if sys.argv[1:] == ["--control"]:
    indices = [2]
if loaded:
    client = int(sys.argv[1])
    GLib.set_prgname(f"aerogrid-editor-{client}")
    indices = range(client, 50, 15)

gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

windows = []
for index in indices:
    window = Gtk.Window(title=f"AeroGridFixture-{index}")
    window.set_default_size(360, 240)
    if os.environ.get("AEROGRID_GESTURES") == "1":
        window.set_titlebar(Gtk.HeaderBar(title=window.get_title()))
    else:
        window.set_decorated(False)
    if loaded:
        editor = Gtk.TextView()
        editor.set_wrap_mode(Gtk.WrapMode.WORD_CHAR)
        editor.get_buffer().set_text(f"Document {index}\n" + "A line of editable text.\n" * 80)
        scroll = Gtk.ScrolledWindow()
        scroll.set_policy(Gtk.PolicyType.AUTOMATIC, Gtk.PolicyType.AUTOMATIC)
        scroll.add(editor)
        window.add(scroll)
    window.show_all()
    windows.append(window)
Gtk.main()
