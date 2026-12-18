// Regenerates THIRD_PARTY_NOTICES.md from Cargo.lock:  cargo metadata --format-version 1 --locked > meta.json && node scripts/third-party-notices.js meta.json
const m=JSON.parse(require('fs').readFileSync(process.argv[2],'utf8'));
const ids=new Set(m.resolve.nodes.map(n=>n.id));
const root=m.resolve.root;
const pk=m.packages.filter(p=>ids.has(p.id)&&p.id!==root).sort((a,b)=>a.name.localeCompare(b.name)||a.version.localeCompare(b.version));
const by={};
for(const p of pk){const l=(p.license||(p.license_file?'see '+p.license_file:'UNKNOWN')).replace(/\//g,' OR ');(by[l]=by[l]||[]).push(p);}
let o='# Third-party notices\n\nArzeno (Rust) is built from the crates below, each under its own licence; this list is generated from `Cargo.lock` (`cargo metadata`). The web UI bundle lists its npm packages in `web/assets/web.js.LICENSE.txt`, and the file icons are the Material Icon Theme (MIT, `web/assets/icons/LICENSE.txt`).\n\n'+pk.length+' crates.\n\n';
o+='## By licence\n\n'+Object.entries(by).sort((a,b)=>b[1].length-a[1].length).map(([l,v])=>`- ${l}: ${v.length}`).join('\n')+'\n\n## Crates\n\n| Crate | Version | Licence | Source |\n|---|---|---|---|\n';
for(const p of pk) o+=`| ${p.name} | ${p.version} | ${(p.license||'see licence file').replace(/\|/g,'/')} | ${p.repository||'https://crates.io/crates/'+p.name} |\n`;
require('fs').writeFileSync('THIRD_PARTY_NOTICES.md',o);
console.log(pk.length,'crates');console.log(Object.entries(by).sort((a,b)=>b[1].length-a[1].length).slice(0,12).map(([l,v])=>l+': '+v.length).join('\n'));
const odd=pk.filter(p=>!p.license||/GPL|AGPL|SSPL|BUSL/i.test(p.license));console.log('ATTENTION:',odd.map(p=>p.name+' '+(p.license||'none')).join(', ')||'none');
