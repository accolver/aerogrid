"""Two resizable Qt 6 top levels; refuse fallback to Xwayland or offscreen."""
from PyQt6.QtCore import Qt, qVersion
from PyQt6.QtWidgets import QApplication, QWidget

app = QApplication(["aerogrid-qt-fixture", "-platform", "wayland"])
if app.platformName() != "wayland":
    raise RuntimeError(f"unexpected Qt platform: {app.platformName()}")
print(f"Qt {qVersion()} ({app.platformName()})", flush=True)
windows = []
for index in range(2):
    window = QWidget()
    window.setWindowFlag(Qt.WindowType.FramelessWindowHint)
    window.setWindowTitle(f"AeroGridFixture-{index}")
    window.resize(360, 240)
    window.show()
    windows.append(window)
raise SystemExit(app.exec())
