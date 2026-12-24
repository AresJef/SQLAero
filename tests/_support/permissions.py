"""Temporarily deny reads of an owned test file."""

from __future__ import annotations

from collections.abc import Generator
from contextlib import contextmanager
import os
from pathlib import Path
import subprocess


@contextmanager
def deny_ca_read(member: Path) -> Generator[None, None, None]:
    if os.name == 'nt':
        # Preserve this one owned file's exact DACL. Deny only read-data to the
        # current SID, retaining the owner's ability to restore its permissions.
        # https://learn.microsoft.com/windows-server/administration/windows-commands/icacls
        identity = subprocess.run(['whoami.exe', '/user', '/fo', 'csv', '/nh'],
                                  capture_output=True, timeout=8, check=True)
        sid = identity.stdout.split(b',')[-1].strip().strip(b'"').decode('ascii')
        if not (sid.startswith('S-1-') and all(part.isdecimal() for part in sid.split('-')[1:])):
            raise AssertionError()
        saved = member.with_suffix('.acl')
        restored = member.with_suffix('.restored-acl')

        def acl(*arguments: str) -> None:
            subprocess.run(['icacls.exe', *arguments, '/q'], cwd=member.parent,
                           capture_output=True, timeout=8, check=True)

        # Prepare only this newly created owned file's baseline. Protection
        # prevents restore from adding inherited ACEs from the parent directory.
        acl(member.name, '/inheritancelevel:d')
        acl(member.name, '/save', saved.name)
        original_acl = saved.read_bytes()
        try:
            acl(member.name, '/deny', f'*{sid}:(RD)')
            yield
        finally:
            acl('.', '/restore', saved.name)
            acl(member.name, '/save', restored.name)
            if restored.read_bytes() != original_acl:
                raise AssertionError('the owned file DACL was not restored exactly')
    else:
        original_mode = member.stat().st_mode
        try:
            member.chmod(0)
            yield
        finally:
            member.chmod(original_mode)
