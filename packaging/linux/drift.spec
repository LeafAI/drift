# Preserve the verified, already stripped musl executable byte for byte.
%global __os_install_post %{nil}
%global debug_package %{nil}
Name: drift
Version: %{drift_version}
Release: %{drift_release}
Summary: Drift AI agent with ACP and a web interface
License: MIT
URL: https://github.com/LeafAI/drift

%description
Runs a loopback ACP server in the signed-in user's systemd session.

%install
mkdir -p "%{buildroot}"
cp -a "%{_topdir}/root/." "%{buildroot}/"

%post -f %{_topdir}/post
%preun -f %{_topdir}/preun

%files
/usr/bin/drift
/usr/lib/systemd/user/drift.service
/usr/lib/systemd/user/default.target.wants/drift.service
%license /usr/share/doc/drift/LICENSE
