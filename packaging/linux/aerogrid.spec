Name:           aerogrid
Version:        0.3.1
Release:        1%{?dist}
Summary:        Cross-platform Rust tiling window manager mimicking AeroSpace

License:        MIT OR Apache-2.0
URL:            https://github.com/accolver/aerogrid
Source0:        %{url}/archive/refs/tags/v%{version}.tar.gz

BuildRequires:  cargo >= 1.89
BuildRequires:  rust >= 1.89
BuildRequires:  systemd-rpm-macros
Requires:       hicolor-icon-theme
Requires:       libglvnd-egl, libglvnd-glx, libwayland-client, libwayland-egl
Requires:       libX11, libX11-xcb, libXcursor, libXi, libxkbcommon, libxkbcommon-x11
Recommends:     wireplumber
Suggests:       zenity, gnome-terminal, kdialog, konsole

%description
AeroGrid is a cross-platform Rust tiling window manager implementing AeroSpace's
tree model, CLI, and ~/.aerogrid.toml across macOS, Linux (X11, GNOME 46-51
Wayland, KDE Plasma 6 Wayland), and Windows.

%prep
%autosetup -n %{name}-%{version}

%build
# Use `--offline` when building in network-isolated Mock/Koji chroots with a vendored tarball.
cargo build --locked --release --bin aerogrid --bin aerogrid-daemon --bin aerogrid-settings

%install
install -Dm755 target/release/aerogrid %{buildroot}%{_bindir}/aerogrid
install -Dm755 target/release/aerogrid-daemon %{buildroot}%{_bindir}/aerogrid-daemon
install -Dm755 target/release/aerogrid-settings %{buildroot}%{_bindir}/aerogrid-settings
install -Dm644 packaging/linux/aerogrid.desktop %{buildroot}%{_datadir}/xsessions/aerogrid.desktop
install -Dm644 packaging/linux/org.aerogrid.Settings.desktop %{buildroot}%{_datadir}/applications/org.aerogrid.Settings.desktop
install -Dm644 docs/assets/aerogrid.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/aerogrid.svg
install -Dm644 packaging/linux/aerogrid.service %{buildroot}%{_userunitdir}/aerogrid.service

install -Dm644 bridges/gnome-shell/metadata.json %{buildroot}%{_datadir}/gnome-shell/extensions/aerogrid@aerogrid.io/metadata.json
install -Dm644 bridges/gnome-shell/compat.js %{buildroot}%{_datadir}/gnome-shell/extensions/aerogrid@aerogrid.io/compat.js
install -Dm644 bridges/gnome-shell/protocol.js %{buildroot}%{_datadir}/gnome-shell/extensions/aerogrid@aerogrid.io/protocol.js
install -Dm644 bridges/gnome-shell/extension.js %{buildroot}%{_datadir}/gnome-shell/extensions/aerogrid@aerogrid.io/extension.js

install -Dm644 bridges/kwin-plasma6/metadata.json %{buildroot}%{_datadir}/kwin/scripts/aerogrid/metadata.json
install -Dm644 bridges/kwin-plasma6/contents/ui/main.qml %{buildroot}%{_datadir}/kwin/scripts/aerogrid/contents/ui/main.qml

%files
%doc README.md TDD.md
%{_bindir}/aerogrid
%{_bindir}/aerogrid-daemon
%{_bindir}/aerogrid-settings
%{_datadir}/xsessions/aerogrid.desktop
%{_datadir}/applications/org.aerogrid.Settings.desktop
%{_datadir}/icons/hicolor/scalable/apps/aerogrid.svg
%{_userunitdir}/aerogrid.service
%{_datadir}/gnome-shell/extensions/aerogrid@aerogrid.io/
%{_datadir}/kwin/scripts/aerogrid/
