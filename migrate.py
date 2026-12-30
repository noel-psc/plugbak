"""Generate a private local configuration without sourcing the old shell script."""
import json
import os
from pathlib import Path
import re
from uuid import UUID


def extract(script):
    values = {}
    for line in script.splitlines():
        match = re.fullmatch(r'(SRC_ROOT|SYNC_USER|ARCHIVE_UUID|BACKUP_UUID|EXCLUDE_DOCS_XWECHAT)="\$\{\1:?-([^$"{}]+)\}"\s*(?:#.*)?', line)
        if match:
            values[match[1]] = match[2]
    folders = re.search(r'^SOURCES=\(([\w -]+)\)$', script, re.MULTILINE)
    if not folders or values.get('EXCLUDE_DOCS_XWECHAT') not in ('0', '1'):
        raise ValueError('unsupported legacy configuration, use config.example.toml')
    return {'user': values['SYNC_USER'], 'source': values['SRC_ROOT'],
            'folders': folders[1].split(), 'exclude_wechat': values['EXCLUDE_DOCS_XWECHAT'] == '1',
            'archive_uuid': str(UUID(values['ARCHIVE_UUID'])), 'kopia_uuid': str(UUID(values['BACKUP_UUID']))}


if __name__ == '__main__':
    data = extract(Path('/usr/local/bin/backup-dispatch.sh').read_text())
    os.umask(0o077)
    with Path('config.local.toml').open('x') as out:
        for key, value in data.items():
            print(key, '=', json.dumps(value, ensure_ascii=False), file=out)
