# Puts what packaging/build.sh made into an RPM. Nothing is compiled here:
# packaging/packages.sh lays the files out and gives their place as "stage".
# The binary needs no library, so one package serves RHEL 8 to 10 and Fedora.

%global debug_package %{nil}
%global _build_id_links none
%global __os_install_post %{nil}
# An xz payload is read by every rpm that is still in use.
%global _binary_payload w6.xzdio
# The same input makes the same package.
%global use_source_date_epoch_as_buildtime 1
%global clamp_mtime_to_source_date_epoch 1
%global _buildhost localhost

Name:           treadmill
Version:        %{package_version}
Release:        1
Summary:        Engine that runs coding agents in an endless, bounded loop
License:        MIT OR Apache-2.0
URL:            https://github.com/narnarman/treadmill
AutoReqProv:    no
Requires:       git-core
# By its path: a minimal system has it from curl-minimal.
Requires:       /usr/bin/curl
Recommends:     bubblewrap
OrderWithRequires(post): systemd

%description
Treadmill plans, builds, tries out and judges changes to a repository, one
iteration after the other, for as long as its budgets allow. The work is done
by a coding agent or a local model; the engine keeps the record, runs the
gates and decides what is merged.

%prep

%build

%install
cp -a %{stage}/. %{buildroot}/

%post
# Without systemd (in a container, say) there is no service to prepare for.
if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers treadmill.conf || :
    systemd-tmpfiles --create treadmill.conf || :
fi
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
fi

%preun
# On removal, not on an upgrade.
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
    systemctl --no-reload disable treadmill@.timer treadmill-watchdog@.timer \
        treadmill-run@.service treadmill-run-all.service >/dev/null 2>&1 || :
    systemctl stop 'treadmill@*' 'treadmill-watchdog@*' 'treadmill-run@*' \
        treadmill-run-all.service >/dev/null 2>&1 || :
fi

%postun
# An engine that is running goes on with the program it was started from: a
# restart would throw away the work an agent has under way.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
fi

%files
%defattr(-,root,root,-)
/usr/bin/treadmill
/usr/lib/systemd/system/treadmill*
/usr/lib/systemd/user/treadmill*
/usr/lib/sysusers.d/treadmill.conf
/usr/lib/tmpfiles.d/treadmill.conf
%dir %attr(0750,root,root) /etc/treadmill
/usr/share/man/man1/treadmill*.1.gz
/usr/share/bash-completion/completions/treadmill
/usr/share/zsh/site-functions/_treadmill
/usr/share/fish/vendor_completions.d/treadmill.fish
%doc /usr/share/doc/treadmill
%license /usr/share/licenses/treadmill
