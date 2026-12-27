const fs = require('node:fs');
const path = require('node:path');

// React 18's streaming renderer can pad a buffer with NULs when a UTF-8
// character straddles two chunks. Browsers turn these into replacement
// characters, including in accessible names and copyable shell commands.
module.exports = function cleanHtml() {
  return {
    name: 'clean-rendered-html',
    postBuild({outDir}) {
      for (const file of fs.readdirSync(outDir, {recursive: true, withFileTypes: true})) {
        if (!file.isFile() || !file.name.endsWith('.html')) continue;
        const page = path.join(file.parentPath, file.name);
        const html = fs.readFileSync(page, 'utf8');
        if (html.includes('\0')) fs.writeFileSync(page, html.replaceAll('\0', ''));
      }
    },
  };
};
