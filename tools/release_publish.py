"""Audit a validation run, reconcile GitHub releases and stage missing PyPI files."""

from __future__ import annotations

import argparse
from collections.abc import Callable
import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import sys
import time
from typing import Any, cast
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen
from zipfile import ZipFile

if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from tools.release_artifacts import PLATFORM_TAGS, RUNTIMES, digest

Record = dict[str, Any]
Transport = Callable[[str, str, bytes | None, str], bytes]
API = 'https://api.github.com'
WORKFLOW = '.github/workflows/gil-nogil-validation.yml'
HOSTED = re.compile(
    r'ubuntu-(?:latest|22\.04|24\.04)(?:-arm)?|windows-(?:latest|2022|2025|11-arm)|'
    r'macos-(?:latest|14|15|26|15-intel|26-intel)')
CANCEL = re.compile(
    r'manual|concurren|supersed|newer (?:run|request)|higher priority|'
    r'cancel(?:l?ed|lation)?\s+by\b|user.{0,30}cancel|cancel.{0,30}user', re.I)
TERMINAL = ('success', 'skipped', 'failure', 'cancelled', 'timed_out', 'startup_failure',
            'action_required', 'neutral', 'stale')
VERSION = re.compile(r'(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}((?:a|b|rc)(?:0|[1-9][0-9]*))?')
MANIFEST = 'release-manifest.json'
SUMS = 'SHA256SUMS'
DISTRIBUTIONS = 'validated-distributions'
BINARY = 'application/octet-stream'


def require(condition: object, detail: str) -> None:
    if not condition:
        raise ValueError(detail)


def positive(value: Any) -> bool:
    return type(value) is int and value > 0


def records(value: Any) -> list[Record]:
    if not isinstance(value, list):
        raise ValueError('Expected an array')
    rows = cast(list[Any], value)
    require(all(isinstance(row, dict) for row in rows), 'Expected JSON objects')
    return rows


def request(method: str, url: str, data: bytes | None, accept: str) -> bytes:
    req = Request(url, data, {'Accept': accept}, method=method)
    if urlsplit(url).hostname in ('api.github.com', 'uploads.github.com'):
        token = os.environ.get('GH_TOKEN') or os.environ.get('GITHUB_TOKEN')
        if token:
            # Artifact downloads redirect to signed storage URLs.
            req.add_unredirected_header('Authorization', f'Bearer {token}')
    if data is not None:
        req.add_header('Content-Type', BINARY if url.startswith('https://uploads.') else 'application/json')
    with urlopen(req, timeout=60) as response:
        require(response.status == (201 if method == 'POST' else 200), f'Unexpected HTTP {response.status}')
        return response.read()


class GitHub:
    def __init__(self, repo: str, transport: Transport = request):
        require(re.fullmatch(r'[\w.-]+/[\w.-]+', repo, re.ASCII) and
                all(part not in ('.', '..') for part in repo.split('/')), 'Invalid repository')
        self.repo = repo
        self.root = f'{API}/repos/{repo}'
        self.transport = transport

    def get(self, path: str) -> Any:
        return json.loads(self.transport('GET', self.root + path, None, 'application/vnd.github+json'))

    def download(self, path: str, accept: str) -> bytes:
        return self.transport('GET', self.root + path, None, accept)

    def download_artifact(self, artifact_id: int) -> bytes:
        return self.download(f'/actions/artifacts/{artifact_id}/zip', 'application/vnd.github+json')

    def pages(self, path: str, key: str = '') -> list[Record]:
        rows: list[Record] = []
        total = None
        page = 1
        while True:
            result = self.get(f'{path}?per_page=100&page={page}')
            if key:
                count = result['total_count']
                require(type(count) is int and count >= 0 and total in (None, count), 'Invalid total_count')
                total = count
                result = result[key]
            batch = records(result)
            require(len(batch) <= 100, 'Oversized page')
            rows.extend(batch)
            if len(batch) < 100 or len(rows) == total:
                require(total is None or total == len(rows), f'Incomplete pagination for {path}')
                return rows
            require(total is None or len(rows) < total, 'Invalid page')
            page += 1

    def unacquired(self, job: Record, sha: str) -> bool:
        labels: Any = job['labels']
        if not (job['conclusion'] == 'cancelled' and job['runner_name'] in (None, '')
                and job['steps'] == [] and isinstance(labels, list) and labels
                and all(isinstance(label, str) and HOSTED.fullmatch(label) for label in cast(list[Any], labels))):
            return False
        match = re.fullmatch(re.escape(self.root) + r'(/check-runs/([1-9][0-9]*))', job['check_run_url'] or '')
        if not match:
            return False
        path, check_id = match.groups()
        check = self.get(path)
        if not (check['head_sha'] == sha and check['app']['slug'] == 'github-actions'
                and str(check['id']) == check_id):
            return False
        count = check['output']['annotations_count']
        annotations = self.pages(path + '/annotations')
        if not positive(count) or count != len(annotations):
            return False
        hosted = False
        for row in annotations:
            text = ' '.join(row.get(field) or '' for field in ('message', 'title', 'raw_details'))
            if CANCEL.search(text):
                return False
            if (row.get('annotation_level') == 'failure' and row.get('path') == '.github'
                    and 'not acquired by runner of type hosted' in (row.get('message') or '').lower()):
                hosted = True
        return hosted

    def current_run(self, run_id: int, sha: str) -> tuple[str, int]:
        require(positive(run_id) and re.fullmatch('[0-9a-f]{40}', sha), 'Invalid build identity')
        run = self.get(f'/actions/runs/{run_id}')
        branch = run['head_branch']
        require(run['id'] == run_id and run['repository']['full_name'] == self.repo
                and run['path'].partition('@')[0] == WORKFLOW
                and run['event'] in ('workflow_dispatch', 'push')
                and (branch == 'main' or (branch.startswith('v') and VERSION.fullmatch(branch[1:])))
                and run['head_sha'] == sha and run['status'] == 'completed'
                and run['conclusion'] == 'success' and positive(run['run_attempt']), 'Untrusted build run')
        return branch, run['run_attempt']

    def audit(self, run_id: int, sha: str) -> tuple[str, list[Record]]:
        path = f'/actions/runs/{run_id}'
        branch, last = self.current_run(run_id, sha)
        audit: list[Record] = []
        seen: set[int] = set()
        for number in range(1, last + 1):
            attempt_path = f'{path}/attempts/{number}'
            attempt = self.get(attempt_path)
            result = attempt['conclusion']
            require(attempt['id'] == run_id and positive(attempt['run_attempt'])
                    and attempt['run_attempt'] == number and attempt['head_sha'] == sha
                    and attempt['status'] == 'completed' and result in TERMINAL, 'Invalid attempt')
            jobs = self.pages(attempt_path + '/jobs', 'jobs')
            require(jobs, 'Empty attempt')
            bad: list[Record] = []
            for job in jobs:
                require(positive(job['id']) and job['id'] not in seen and job['run_id'] == run_id
                        and positive(job['run_attempt']) and job['run_attempt'] == number
                        and job['status'] == 'completed'
                        and job['conclusion'] in TERMINAL and isinstance(job['steps'], list)
                        and {'runner_name', 'labels', 'check_run_url'} <= job.keys(), 'Invalid job')
                seen.add(job['id'])
                if job['conclusion'] not in ('success', 'skipped'):
                    bad.append(job)
            category = 'real_failure'
            if result == 'success' and not bad and any(job['conclusion'] == 'success' for job in jobs):
                category = 'effective_success'
            elif result in ('cancelled', 'failure') and bad and all(self.unacquired(job, sha) for job in bad):
                category = 'exempt_unacquired'
            details = [dict(id=job['id'], conclusion=job['conclusion'], runner_name=job['runner_name'],
                            labels=job['labels'], step_count=len(job['steps']), check_run_url=job['check_run_url'])
                       for job in jobs]
            audit.append(dict(run_attempt=number, conclusion=result, classification=category, jobs=details))
        require(self.current_run(run_id, sha) == (branch, last), 'Run changed during audit')
        validate_history(audit, last)
        return branch, audit


def validate_history(audit: list[Record], last: int) -> None:
    require(positive(last) and len(audit) == last and
            all(row['run_attempt'] == i for i, row in enumerate(audit, 1)), 'Incomplete history')
    classes = [row['classification'] for row in audit]
    require(classes[-1] == 'effective_success' and classes.count('real_failure') <= 2
            and set(classes[:-1]) <= {'real_failure', 'exempt_unacquired'}, 'Build retry policy violated')


def safe_path(path: Path) -> None:
    for entry in (path, *path.parents):
        require(entry.name.casefold() not in ('dist', 'evidence') and not entry.is_symlink(),
                f'Protected or linked path: {entry}')
    require(not {'dist', 'evidence'}.intersection(p.casefold() for p in path.resolve().parts),
            f'Protected path: {path}')
    if path.exists():
        require(path.is_dir() or (path.is_file() and path.stat().st_nlink == 1), f'Unsafe file: {path}')


def write(path: Path, data: bytes) -> None:
    safe_path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open('xb') as stream:
        stream.write(data)


def empty_directory(path: Path) -> None:
    safe_path(path)
    path.mkdir(parents=True, exist_ok=True)
    require(not any(path.iterdir()), f'Expected empty directory: {path}')


def unpack(data: bytes, directory: Path, names: set[str]) -> None:
    # Only generated flat filenames can reach the filesystem.
    with ZipFile(io.BytesIO(data)) as archive:
        members = archive.infolist()
        require(len(members) == len(names) and set(archive.namelist()) == names, 'Unexpected ZIP members')
        for member in members:
            require(member.orig_filename == member.filename and
                    stat.S_IFMT(member.external_attr >> 16) in (0, stat.S_IFREG), 'Unsafe ZIP member')
            write(directory / member.filename, archive.read(member))


def metadata(version: str) -> Record:
    match = VERSION.fullmatch(version)
    if not match:
        raise ValueError('Invalid SQLAero version')
    tag = 'v' + version
    return dict(version=version, tag=tag, release_title=f'SQLAero {tag}',
                prerelease=bool(match[1]), notes_path=f'docs/releases/{tag}.md')


def matrix(version: str) -> dict[tuple[str, str, str], str]:
    return {(target, python, abi): f'sqlaero-{version}-{python}-{abi}-{platform}.whl'
            for target, platform in PLATFORM_TAGS.items() for python, abi in RUNTIMES}


def index(rows: Any, names: set[str]) -> dict[str, Record]:
    files: dict[str, Record] = {}
    for row in records(rows):
        name = row['name']
        require(name in names and name not in files and positive(row['size'])
                and re.fullmatch('[0-9a-f]{64}', row['sha256']), f'Invalid file record: {name}')
        files[name] = row
    require(files.keys() == names, 'Incomplete file list')
    return files


def manifest_files(manifest: Record, sha: str) -> dict[str, Record]:
    version = manifest['version']
    metadata(version)
    require(manifest['source_commit'] == sha and re.fullmatch('[0-9a-f]{40}', sha), 'Wrong source commit')
    expected = matrix(version)
    wheels = records(manifest['wheels'])
    for wheel in wheels:
        key = (wheel['platform'], wheel['python'], wheel['abi'])
        require(wheel['file'] == expected[key] and wheel['version'] == version, 'Wrong wheel identity')
    sdist = f'sqlaero-{version}.tar.gz'
    require(manifest['sdist']['file'] == sdist, 'Wrong sdist')
    files = index([dict(name=row['file'], size=row['bytes'], sha256=row['sha256'])
                   for row in [*wheels, manifest['sdist']]], {*expected.values(), sdist})
    pending = {(kind, *key) for key in expected for kind in ('original', 'sdist')}
    for identity in records(manifest['evidence']):
        key = (identity['platform'], identity['python'], identity['abi'])
        kind = identity['kind']
        pending.remove((kind, *key))
        totals = identity['tests']
        require(positive(totals['tests']) and 0 <= totals['skipped'] < totals['tests']
                and totals['errors'] == totals['failures'] == 0
                and identity['providers']['platform'] == key[0]
                and identity['providers']['free_threaded'] is key[2].endswith('t')
                and re.fullmatch('[0-9a-f]{64}', identity['wheel_sha256'])
                and (kind != 'original' or identity['wheel_sha256'] == files[expected[key]]['sha256']),
                'Invalid installed test identity')
    require(not pending, 'Missing installed test identities')
    return files


def local_record(path: Path) -> Record:
    safe_path(path)
    require(path.is_file(), f'Expected regular file: {path}')
    return dict(name=path.name, size=path.stat().st_size, sha256=digest(path))


def check_local(directory: Path, files: dict[str, Record]) -> None:
    safe_path(directory)
    require({path.name for path in directory.iterdir()} == files.keys(), 'Unexpected distribution contents')
    for name, row in files.items():
        require(local_record(directory / name) == row, f'Local file mismatch: {name}')


def preflight(github: GitHub, run_id: int, sha: str, work: Path) -> Record:
    branch, audit = github.audit(run_id, sha)
    artifacts = github.pages(f'/actions/runs/{run_id}/artifacts', 'artifacts')
    ids: dict[str, int] = {}
    for artifact in artifacts:
        name = artifact['name']
        if name in (DISTRIBUTIONS, 'release-manifest'):
            source = artifact['workflow_run']
            require(name not in ids and artifact['expired'] is False and positive(artifact['id'])
                    and source['id'] == run_id and source['head_sha'] == sha, 'Invalid source artifact')
            ids[name] = artifact['id']
    require(len(set(ids.values())) == 2, 'Missing or aliased artifacts')
    empty_directory(work)
    unpack(github.download_artifact(ids['release-manifest']), work, {MANIFEST, SUMS})
    manifest = json.loads((work / MANIFEST).read_bytes())
    files = manifest_files(manifest, sha)
    info = metadata(manifest['version'])
    require(branch in ('main', info['tag']), 'Tag differs from manifest version')
    sums = (work / SUMS).read_bytes().decode('ascii').splitlines()
    require(len(sums) == len(files) and set(sums) == {f"{row['sha256']}  {name}" for name, row in files.items()},
            'SHA256SUMS mismatch')
    directory = work / DISTRIBUTIONS
    unpack(github.download_artifact(ids[DISTRIBUTIONS]), directory, set(files))
    check_local(directory, files)
    notes = github.download(f"/contents/{info['notes_path']}?ref={sha}", 'application/vnd.github.raw+json')
    require(notes.decode().strip(), 'Empty release notes')
    write(work / info['notes_path'], notes)
    plan = dict(**info, repo=github.repo, build_run_id=run_id, build_run_attempt=len(audit),
                 expected_sha=sha, notes_sha256=hashlib.sha256(notes).hexdigest(), artifact_ids=ids,
                 github_assets=[*files.values(), local_record(work / MANIFEST), local_record(work / SUMS)],
                 pypi_files=list(files.values()), audit=audit)
    require(github.current_run(run_id, sha) == (branch, len(audit)), 'Run changed during preflight')
    return plan


def plan_files(plan: Record) -> dict[str, Record]:
    version = plan['version']
    require(metadata(version).items() <= plan.items() and type(plan['prerelease']) is bool
            and positive(plan['build_run_id']) and re.fullmatch('[0-9a-f]{40}', plan['expected_sha']),
            'Invalid publish plan')
    ids: dict[str, int] = plan['artifact_ids']
    require(ids.keys() == {DISTRIBUTIONS, 'release-manifest'} and all(positive(i) for i in ids.values())
            and len(set(ids.values())) == 2, 'Invalid source artifact IDs')
    validate_history(records(plan['audit']), plan['build_run_attempt'])
    names = {*matrix(version).values(), f'sqlaero-{version}.tar.gz'}
    files = index(plan['pypi_files'], names)
    assets = index(plan['github_assets'], names | {MANIFEST, SUMS})
    require(all(assets[name] == row for name, row in files.items()), 'Inconsistent publish plan')
    return files


def tag_exists(github: GitHub, tag: str, sha: str) -> bool:
    ref = f'refs/tags/{tag}'
    try:
        result = github.get(f'/git/ref/tags/{tag}')
    except HTTPError as error:
        if error.code == 404:
            return False
        raise
    if isinstance(result, list):
        refs = records(result)
        require(all(isinstance(row['ref'], str) and row['ref'].startswith('refs/tags/') for row in refs),
                'Malformed tag listing')
        matches = [row for row in refs if row['ref'] == ref]
        if not matches:
            return False
        require(len(matches) == 1, 'Duplicate tag')
        result = matches[0]
    require(result['ref'] == ref, 'Unexpected tag ref')
    target = result['object']
    for _ in range(10):
        if target['type'] == 'commit':
            require(target['sha'] == sha, 'Tag points to another commit')
            return True
        require(target['type'] == 'tag' and re.fullmatch('[0-9a-f]{40}', target['sha']), 'Invalid tag object')
        target = github.get('/git/tags/' + target['sha'])['object']
    raise ValueError('Too many nested tags')


def normalize(body: str) -> str:
    return body.replace('\r\n', '\n').rstrip('\n')


def find_release(github: GitHub, desired: Record) -> Record | None:
    releases = github.pages('/releases')
    matches: list[Record] = []
    for row in releases:
        tag = row.get('tag_name')
        require(type(row.get('draft')) is bool, 'Malformed release listing')
        if row['draft'] and tag is None:
            continue
        require(isinstance(tag, str) and (row['draft'] or tag), 'Malformed release listing')
        if tag == desired['tag_name']:
            matches.append(row)
    if not matches:
        return None
    release = matches[0]
    require(len(matches) == 1 and positive(release['id'])
            and release['name'] == desired['name'] and release['prerelease'] is desired['prerelease']
            and normalize(release['body']) == normalize(desired['body'])
            and release.get('target_commitish') == desired['target_commitish'],
            'Conflicting GitHub Release')
    return release


def missing_assets(github: GitHub, release_id: int, assets: dict[str, Record]) -> set[str]:
    missing = set(assets)
    for asset in github.pages(f'/releases/{release_id}/assets'):
        name = asset['name']
        require(name in missing and asset['state'] == 'uploaded' and positive(asset['id'])
                and positive(asset['size']) and asset['size'] == assets[name]['size'],
                f'Unexpected or incomplete asset: {name}')
        checksum = asset.get('digest')
        if checksum is None:
            data = github.download(f"/releases/assets/{asset['id']}", BINARY)
            require(len(data) == asset['size'], f'Truncated asset: {name}')
            checksum = 'sha256:' + hashlib.sha256(data).hexdigest()
        require(checksum == 'sha256:' + assets[name]['sha256'], f'Asset digest mismatch: {name}')
        missing.remove(name)
    return missing


def create(github: GitHub, url: str, data: bytes) -> None:
    # A concurrent creator can win between GET and POST. Always read back
    # the exact resource, including after a 422 validation response.
    try:
        github.transport('POST', url, data, 'application/vnd.github+json')
    except HTTPError as error:
        if error.code != 422:
            raise


def publish_github(github: GitHub, plan: Record, work: Path) -> Record:
    files = plan_files(plan)
    require(github.repo == plan['repo'], 'Repository mismatch')
    check_local(work / DISTRIBUTIONS, files)
    assets = {row['name']: row for row in plan['github_assets']}
    for name in (MANIFEST, SUMS):
        require(local_record(work / name) == assets[name], f'Changed {name}')
    sha, tag = plan['expected_sha'], plan['tag']
    require(manifest_files(json.loads((work / MANIFEST).read_bytes()), sha) == files, 'Manifest mismatch')
    notes = work / plan['notes_path']
    require(local_record(notes)['sha256'] == plan['notes_sha256'], 'Changed release notes')
    desired = dict(tag_name=tag, name=plan['release_title'], body=notes.read_bytes().decode(),
                   prerelease=plan['prerelease'], target_commitish=sha, draft=True)
    tagged = tag_exists(github, tag, sha)
    release = find_release(github, desired)
    missing = missing_assets(github, release['id'], assets) if release else set(assets)
    if not tagged:
        create(github, github.root + '/git/refs', json.dumps(dict(ref=f'refs/tags/{tag}', sha=sha)).encode())
        require(tag_exists(github, tag, sha), 'Tag creation failed')
    if release is None:
        create(github, github.root + '/releases', json.dumps(desired).encode())
        release = find_release(github, desired)
        if release is None:
            raise ValueError('Release creation failed')
        missing = missing_assets(github, release['id'], assets)
    release_id = release['id']
    uploads = f'https://uploads.github.com/repos/{github.repo}/releases/{release_id}/assets'
    for name in sorted(missing):
        path = work / DISTRIBUTIONS / name if name in files else work / name
        data = path.read_bytes()
        require(hashlib.sha256(data).hexdigest() == assets[name]['sha256'], f'Changed asset: {name}')
        try:
            github.transport('POST', uploads + '?name=' + name, data, 'application/vnd.github+json')
        except HTTPError as error:
            if error.code != 422:
                raise
            require(name not in missing_assets(github, release_id, assets), f'Unresolved upload: {name}')
    require(not missing_assets(github, release_id, assets), 'Missing release assets')
    if release['draft']:
        current = find_release(github, desired)
        if current is None or current['id'] != release_id:
            raise ValueError('Release changed during upload')
        if current['draft']:
            require(tag_exists(github, tag, sha), 'Tag disappeared during upload')
            github.transport('PATCH', f'{github.root}/releases/{release_id}', b'{"draft":false}',
                             'application/vnd.github+json')
            published = find_release(github, desired)
            require(published and published['id'] == release_id and not published['draft'], 'Still draft')
    return dict(tag=tag, release_id=release_id, assets=len(assets))


def pypi_files(transport: Transport, version: str, files: dict[str, Record]) -> dict[str, Record]:
    url = f'https://pypi.org/pypi/sqlaero/{version}/json'
    try:
        result = json.loads(transport('GET', url, None, 'application/json'))
    except HTTPError as error:
        if error.code == 404:
            return {}
        raise
    found: dict[str, Record] = {}
    for row in records(result['urls']):
        name = row['filename']
        require(name in files and name not in found and row['digests']['sha256'] == files[name]['sha256'],
                f'Unexpected or conflicting PyPI file: {name}')
        found[name] = row
    return found


def prepare_pypi(plan: Record, directory: Path, stage: Path, transport: Transport = request) -> Record:
    work = directory.parent.resolve()
    destination = stage.resolve()
    require(not destination.is_relative_to(work) and not work.is_relative_to(destination),
            'PyPI staging and preflight directories must be separate')
    files = plan_files(plan)
    check_local(directory, files)
    found = pypi_files(transport, plan['version'], files)
    missing = sorted(files.keys() - found.keys())
    empty_directory(stage)
    for name in missing:
        data = (directory / name).read_bytes()
        require(hashlib.sha256(data).hexdigest() == files[name]['sha256'], f'Changed distribution: {name}')
        write(stage / name, data)
    return dict(upload_needed=bool(missing), files=missing)


def verify_pypi(source: Record, verify_sdist_bytes: bool = False, attempts: int = 6, interval: float = 10,
                transport: Transport = request, sleep: Callable[[float], None] = time.sleep) -> Record:
    require(1 <= attempts <= 6 and 0 <= interval < float('inf'), 'Invalid retry window')
    files = plan_files(source) if 'pypi_files' in source else manifest_files(source, source['source_commit'])
    version = source['version']
    for attempt in range(1, attempts + 1):
        try:
            found = pypi_files(transport, version, files)
            if found.keys() == files.keys():
                if verify_sdist_bytes:
                    name = f'sqlaero-{version}.tar.gz'
                    url: str = found[name]['url']
                    parts = urlsplit(url)
                    require(parts.scheme == 'https' and parts.netloc == 'files.pythonhosted.org'
                            and parts.path.endswith('/' + name), 'Unexpected sdist URL')
                    data = transport('GET', url, None, BINARY)
                    require(len(data) == files[name]['size'] and hashlib.sha256(data).hexdigest() ==
                            files[name]['sha256'], 'PyPI sdist bytes differ')
                return dict(version=version, verified=len(found), attempts=attempt, sdist_bytes=verify_sdist_bytes)
        except HTTPError as error:
            if error.code not in (404, 429) and error.code < 500:
                raise
            if attempt == attempts:
                raise
        except OSError:
            if attempt == attempts:
                raise
        if attempt < attempts:
            sleep(interval)
    raise ValueError('PyPI file set incomplete after retry window')


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    pre = commands.add_parser('preflight', help='Audit and download exact Actions artifacts')
    pre.add_argument('--repo', required=True)
    pre.add_argument('--build-run-id', type=int, required=True)
    pre.add_argument('--expected-sha', required=True)
    publish = commands.add_parser('publish-github', help='Reconcile tag, release and assets')
    publish.add_argument('--repo', required=True)
    prepare = commands.add_parser('prepare-pypi-upload', help='Stage only absent PyPI files')
    prepare.add_argument('--stage-dir', type=Path, required=True)
    verify = commands.add_parser('verify-pypi', help='Verify the complete published file set')
    source = verify.add_mutually_exclusive_group(required=True)
    source.add_argument('--plan', type=Path)
    source.add_argument('--manifest', type=Path)
    verify.add_argument('--verify-sdist-bytes', action='store_true')
    verify.add_argument('--attempts', type=int, default=6)
    verify.add_argument('--interval', type=float, default=10)
    for command in (pre, publish, prepare, verify):
        command.add_argument('--output', type=Path, help='New JSON file (preflight defaults to WORK/publish-plan.json)')
        command.add_argument('--json', action='store_true', help='Print compact JSON')
        if command != verify:
            command.add_argument('--work-dir', type=Path, required=True, help='Preflight bundle directory')
        if command in (publish, prepare):
            command.add_argument('--plan', type=Path, required=True)
    args = parser.parse_args()
    output: Path | None = args.output
    if args.command == 'preflight' and output is None:
        output = args.work_dir / 'publish-plan.json'
    if output is not None:
        safe_path(output)
        require(not output.exists(), 'Output already exists')
        if args.command == 'prepare-pypi-upload':
            require(not output.resolve().is_relative_to(args.stage_dir.resolve()), 'Output inside upload directory')
        if args.command != 'verify-pypi':
            require(not output.resolve().is_relative_to((args.work_dir / DISTRIBUTIONS).resolve()),
                    'Output inside distributions')
    if args.command == 'preflight':
        result = preflight(GitHub(args.repo), args.build_run_id, args.expected_sha, args.work_dir)
    elif args.command == 'verify-pypi':
        result = verify_pypi(json.loads((args.plan or args.manifest).read_bytes()),
                             args.verify_sdist_bytes, args.attempts, args.interval)
    else:
        plan = json.loads(args.plan.read_bytes())
        if args.command == 'publish-github':
            result = publish_github(GitHub(args.repo), plan, args.work_dir)
        else:
            result = prepare_pypi(plan, args.work_dir / DISTRIBUTIONS, args.stage_dir)
    encoded = json.dumps(result, indent=None if args.json else 2) + '\n'
    if output is not None:
        write(output, encoded.encode())
    print(encoded, end='')


if __name__ == '__main__':
    main()
