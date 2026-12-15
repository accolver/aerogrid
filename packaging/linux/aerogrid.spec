Name:           aerogrid
Version:        0.5.0
Release:        1%{?dist}
Summary:        Cross-platform Rust tiling window manager mimicking AeroSpace

License:        MIT OR Apache-2.0
URL:            https://github.com/accolver/aerogrid
Source0:        %{url}/archive/refs/tags/v%{version}/%{name}-%{version}.tar.gz

BuildRequires:  cargo >= 1.85
BuildRequires:  rust >= 1.85
BuildRequires:  systemd-rpm-macros
Recommends:     wireplumber

%description
AeroGrid is a cross-platform Rust tiling window manager implementing AeroSpace's
tree model, CLI, and ~/.aerospace.toml across macOS, Linux (X11, GNOME 46-51
Wayland, KDE Plasma 6 Wayland), and Windows.

%prep
%autosetup -n %{name}-%{version}

%build
# Use `--offline` when building in network-isolated Mock/Koji chroots with a vendored tarball.
cargo build --locked --release --bin aerospace --bin aerospaced

%install
install -Dm755 target/release/aerospace %{buildroot}%{_bindir}/aerospace
install -Dm755 target/release/aerospaced %{buildroot}%{_bindir}/aerospaced
install -Dm644 packaging/linux/aerospace.desktop %{buildroot}%{_datadir}/xsessions/aerospace.desktop
install -Dm644 packaging/linux/aerospace-rs.service %{buildroot}%{_userunitdir}/aerospace-rs.service

install -Dm644 bridges/gnome-shell/metadata.json %{buildroot}%{_datadir}/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/metadata.json
install -Dm644 bridges/gnome-shell/compat.js %{buildroot}%{_datadir}/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/compat.js
install -Dm644 bridges/gnome-shell/protocol.js %{buildroot}%{_datadir}/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/protocol.js
install -Dm644 bridges/gnome-shell/extension.js %{buildroot}%{_datadir}/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/extension.js

install -Dm644 bridges/kwin-plasma6/metadata.json %{buildroot}%{_datadir}/kwin/scripts/aerospace-rs/metadata.json
install -Dm644 bridges/kwin-plasma6/contents/ui/main.qml %{buildroot}%{_datadir}/kwin/scripts/aerospace-rs/contents/ui/main.qml

%files
%doc README.md TDD.md
%{_bindir}/aerospace
%{_bindir}/aerospaced
%{_datadir}/xsessions/aerospace.desktop
%{_userunitdir}/aerospace-rs.service
%{_datadir}/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/
%{_datadir}/kwin/scripts/aerospace-rs/
