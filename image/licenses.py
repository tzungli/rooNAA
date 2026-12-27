# Writes LICENSES-program.txt. Run it in the main folder after the dependencies changed.
import json,subprocess
m=json.loads(subprocess.run(['cargo','metadata','--format-version','1','--filter-platform','aarch64-unknown-linux-musl'],capture_output=True,text=True,check=True).stdout)
kinds={}
for n in m['resolve']['nodes']:
    kinds[n['id']]=n
ids={p['id']:p for p in m['packages']}
root=m['resolve']['root']; seen=set(); todo=[root]
while todo:
    i=todo.pop()
    if i in seen: continue
    seen.add(i)
    for d in kinds[i]['deps']:
        if any(k['kind'] is None for k in d['dep_kinds']) and 'proc-macro' not in ids[d['pkg']]['targets'][0]['kind']: todo.append(d['pkg'])
seen.discard(root)
out=["The rooNAA program contains these open source parts. Those under the MPL-2.0 (Symphonia, which",
"decodes the audio files) are used without changes; their source is at the addresses below.",""]
for p in sorted((ids[i] for i in seen),key=lambda p:p['name']):
    out.append(f"{p['name']} {p['version']}, {p['license']}\n    {p.get('repository') or 'https://crates.io/crates/'+p['name']}")
out+=["","License texts: https://www.mozilla.org/MPL/2.0/ , https://opensource.org/license/mit ,","https://opensource.org/license/bsd-3-clause , https://www.apache.org/licenses/LICENSE-2.0 , https://www.zlib.net/zlib_license.html ,","https://opensource.org/license/isc-license-txt , https://cdla.dev/permissive-2-0/"]
open('LICENSES-program.txt','w').write('\n'.join(out)+'\n')
