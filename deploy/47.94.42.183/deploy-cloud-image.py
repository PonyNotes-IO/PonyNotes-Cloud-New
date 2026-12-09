"""Build the current Cloud worktree on Docker Desktop and deploy it to the test server."""
import argparse
import base64
from datetime import datetime
import getpass
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import uuid

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SPEC = importlib.util.spec_from_file_location('deploy_test', HERE / 'deploy-test.py')
legacy = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(legacy)


def source_filter(entry):
    if entry.name == '.':
        return entry
    if entry.name == './Dockerfile' or Path(entry.name).name in {'deploy_cloud_windows.sh', 'deploy.env'}:
        return None
    return legacy.include_source(entry)


def build(image):
    with tempfile.TemporaryDirectory(prefix='ponynotes-cloud-context-') as directory:
        context = Path(directory) / 'source.tar'
        with tarfile.open(context, 'w') as archive:
            archive.add(REPO, arcname='.', filter=source_filter)
            archive.add(HERE / 'Dockerfile.local-image', arcname='Dockerfile')
        staged = Path(directory) / 'context'
        staged.mkdir()
        with tarfile.open(context) as archive:
            archive.extractall(staged, filter='data')
        subprocess.run(['docker', 'buildx', 'build', '--platform', 'linux/amd64', '--load',
                        '--progress', 'plain', '-t', image, str(staged)], check=True)


def inspect(image):
    return json.loads(subprocess.check_output(['docker', 'image', 'inspect', image], text=True))[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--release', default='test-local-' + datetime.now().strftime('%Y%m%d-%H%M%S-') + uuid.uuid4().hex[:8])
    parser.add_argument('--key', type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--build-only', action='store_true')
    mode.add_argument('--deploy-only', action='store_true', help='Upload an existing local image for --release')
    args = parser.parse_args()
    if not re.fullmatch(r'test-local-[0-9]{8}-[0-9]{6}-[0-9a-f]{8}', args.release):
        parser.error('invalid release ID')
    image = 'ponynotes/cloud:' + args.release
    print('Release:', image, flush=True)
    if not args.deploy_only:
        build(image)
    meta = inspect(image)
    if (meta['Os'], meta['Architecture']) != ('linux', 'amd64'):
        raise RuntimeError('Expected a linux/amd64 image')
    subprocess.run(['docker', 'run', '--rm', '--network', 'none', '--entrypoint', 'sh', image, '-ec',
                    'test -x /usr/local/bin/appflowy_cloud; libs=$(ldd /usr/local/bin/appflowy_cloud); '
                    'if printf "%s\\n" "$libs" | grep "not found"; then exit 1; fi'], check=True)
    if args.build_only:
        print('Local image verified:', meta['Id'])
        return
    deploy(args, image, meta['Id'])


def deploy(args, image, image_id):
    import paramiko

    password = os.environ.get('PONYNOTES_SSH_PASSWORD')
    password_file = HERE.parents[2] / 'deploy' / '.ssh_pass'
    if not args.key and not password:
        password = password_file.read_text().strip() if password_file.exists() else getpass.getpass('Test server SSH password: ')
    with tempfile.TemporaryDirectory(prefix='ponynotes-cloud-image-') as directory:
        archive = Path(directory) / 'cloud-image.tar.gz'
        with subprocess.Popen(['docker', 'save', image], stdout=subprocess.PIPE) as save:
            with gzip.open(archive, 'wb', compresslevel=3) as compressed:
                shutil.copyfileobj(save.stdout, compressed, length=1024 * 1024)
            if save.wait():
                raise RuntimeError('docker save failed')
        with archive.open('rb') as source:
            checksum = hashlib.file_digest(source, 'sha256').hexdigest()
        size = archive.stat().st_size
        print(f'Uploading {size / 1048576:.1f} MiB to {legacy.HOST}', flush=True)
        destination = legacy.REMOTE + '/releases/' + args.release
        with paramiko.SSHClient() as client:
            client.get_host_keys().add(legacy.HOST, 'ssh-ed25519', paramiko.Ed25519Key(data=base64.b64decode(legacy.HOST_KEY)))
            client.connect(legacy.HOST, username='root', key_filename=str(args.key) if args.key else None,
                           password=None if args.key else password, look_for_keys=False, allow_agent=False,
                           timeout=40, auth_timeout=150, banner_timeout=60)
            client.get_transport().set_keepalive(30)
            legacy.remote_run(client, shlex.join(['mkdir', '-m', '700', destination]))
            upload(client, archive, destination + '/cloud-image.tar.gz', size)
            script = (HERE / 'switch-cloud-image.sh').read_bytes().replace(b'\r\n', b'\n')
            legacy.remote_run(client, 'bash -n', script)
            legacy.remote_run(client, 'umask 077; cat > ' + shlex.quote(destination + '/switch-cloud-image.sh'), script)
            legacy.remote_run(client, shlex.join(['bash', destination + '/switch-cloud-image.sh', args.release, image_id, checksum]))


def upload(client, archive, path, size):
    channel = client.get_transport().open_session()
    channel.set_combine_stderr(True)
    channel.exec_command('umask 077; cat > ' + shlex.quote(path))
    sent = reported = 0
    with archive.open('rb') as source:
        while data := source.read(1024 * 1024):
            channel.sendall(data)
            sent += len(data)
            if sent - reported >= 16 * 1048576 or sent == size:
                print(f'Upload: {sent / 1048576:.1f}/{size / 1048576:.1f} MiB', flush=True)
                reported = sent
    channel.shutdown_write()
    output = channel.makefile('rb').read().decode(errors='replace')
    if channel.recv_exit_status():
        raise RuntimeError('Upload failed: ' + output)


if __name__ == '__main__':
    try:
        main()
    except (Exception, KeyboardInterrupt) as error:
        print('Deployment failed:', error, file=sys.stderr)
        sys.exit(1)
