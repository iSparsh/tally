%{!?upstream:%global upstream 0.1.0-alpha.4}
%global debug_package %{nil}
%global __strip /bin/true

Name:           tally-fm
Version:        %(echo %{upstream} | tr - '~')
Release:        1%{?dist}
Summary:        Fast, native file manager for Wayland
License:        MIT
URL:            https://github.com/iSparsh/tally
Source0:        %{url}/releases/download/v%{upstream}/%{name}-%{upstream}-linux-%{_target_cpu}.tar.gz
ExclusiveArch:  x86_64 aarch64

Requires:       libfontconfig.so.1()(64bit)
Requires:       libwayland-client.so.0()(64bit)
Requires:       libxkbcommon.so.0()(64bit)
Requires:       libvulkan.so.1()(64bit)
Requires:       shared-mime-info
Requires:       hicolor-icon-theme
Conflicts:      tally

Recommends:     mesa-vulkan-drivers
Recommends:     libvulkan_lvp
Recommends:     (dejavu-sans-fonts or google-noto-sans-fonts or liberation-fonts or dejavu-fonts)
Recommends:     /usr/bin/bwrap
Recommends:     gvfs
Recommends:     gvfs-backends
Recommends:     udisks2
Recommends:     libheif.so.1()(64bit)
Recommends:     libdav1d.so.7()(64bit)
Recommends:     libgstreamer-1.0.so.0()(64bit)
Recommends:     gstreamer1-plugins-base
Recommends:     gstreamer-plugins-base
Recommends:     gstreamer1-plugins-good
Recommends:     gstreamer-plugins-good
Recommends:     /usr/bin/pdftoppm
Recommends:     /usr/bin/ffmpeg
Recommends:     xdg-desktop-portal
Suggests:       /usr/bin/7z
Suggests:       fuse3
Suggests:       rclone
Suggests:       fuse-sshfs
Suggests:       sshfs
Suggests:       tailscale
Suggests:       zoxide

%description
Grid, list and Miller views, tabs and split view, archives, drives, remote
locations, a command palette that searches files, and a desktop file chooser.

%prep
%setup -q -n %{name}-%{upstream}-linux-%{_target_cpu}

%install
mkdir -p %{buildroot}
cp -a usr %{buildroot}/

%files
%{_bindir}/tally
%{_datadir}/applications/dev.tally.Tally.desktop
%{_datadir}/icons/hicolor/scalable/apps/dev.tally.Tally.svg
%{_datadir}/metainfo/dev.tally.Tally.metainfo.xml
%{_datadir}/xdg-desktop-portal/portals/tally.portal
%{_datadir}/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service
/usr/lib/systemd/user/tally-portal.service
%dir %{_datadir}/doc/tally
%license %{_datadir}/doc/tally/LICENSE
%doc %{_datadir}/doc/tally/README.md
