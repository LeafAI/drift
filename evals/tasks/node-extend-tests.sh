PROMPT='In this Node project, `slugify` should also strip characters that are not ASCII letters, digits or hyphens, collapse repeated hyphens, and trim leading/trailing hyphens (e.g. `"  Héllo,  World!! "` -> `"hllo-world"`). Update `slugify.js`, add tests for those cases in `slugify.test.js`, and make `node --test` pass.'
setup() { source "$FIXTURES/node_pkg.sh"; }
solve() {
  cat > slugify.js <<'E'
export function slugify(input) {
  return input.trim().toLowerCase().replace(/\s+/g, '-').replace(/[^a-z0-9-]/g, '').replace(/-+/g, '-').replace(/^-|-$/g, '');
}
E
  echo "test('strip', () => assert.equal(slugify('a!--b-'), 'a-b'));" >> slugify.test.js
}
verify() {
  node --test && test "$(grep -c 'slugify(' slugify.test.js)" -ge 2
  node -e "import('./slugify.js').then(({slugify:s})=>{for(const [i,o] of [['  Héllo,  World!! ','hllo-world'],['a--b','a-b'],['--x--','x'],['a & b','a-b']])if(s(i)!==o){console.error(i,s(i));process.exit(1)}})"
}
