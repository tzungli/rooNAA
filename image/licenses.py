# Writes LICENSES-program.txt. Run it in the main folder after the dependencies changed.
import json,os,subprocess
MUSL="""Copyright (c) 2005-2020 Rich Felker, et al.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""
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
out.append("Rust standard library, MIT OR Apache-2.0\n    https://github.com/rust-lang/rust")
out.append("musl, statically linked with the program, MIT\n    https://musl.libc.org")

# The licences ask for their text and the names of the authors to go along with the program
texts={}
def take(name,folder,pick):
    for f in sorted(os.listdir(folder)):
        full=os.path.join(folder,f)
        if os.path.isfile(full) and pick(f.upper()):
            text=open(full,encoding='utf-8',errors='replace').read().replace('\r\n','\n').strip()
            texts.setdefault(text,[]).append(name)
for p in sorted((ids[i] for i in seen),key=lambda p:p['name']):
    take(p['name'],os.path.dirname(p['manifest_path']),lambda f:any(w in f for w in ('LICEN','COPYING','NOTICE','COPYRIGHT')))
sysroot=subprocess.run(['rustc','--print','sysroot'],capture_output=True,text=True,check=True).stdout.strip()
take('Rust standard library',sysroot+'/share/doc/rustfmt',lambda f:'LICEN' in f)
texts[MUSL]=['musl']
for text,names in texts.items():
    out+=["","","--- "+", ".join(dict.fromkeys(names))+" ---","",text]
open('LICENSES-program.txt','w').write('\n'.join(out)+'\n')
