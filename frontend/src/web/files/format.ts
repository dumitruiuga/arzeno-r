/**
 * Code formatting for the built-in editor: Prettier's standalone build, loaded (with only the plugin the file's
 * language needs) the first time someone asks, so opening the editor does not pay for it.
 */

type Parser = 'babel' | 'babel-ts' | 'typescript' | 'json' | 'json5' | 'css' | 'scss' | 'less' | 'html' | 'vue' | 'markdown' | 'yaml' | 'graphql';

const BY_EXTENSION: Record<string, { parser: Parser; plugins: Array<'babel' | 'estree' | 'typescript' | 'postcss' | 'html' | 'markdown' | 'yaml' | 'graphql'> }> = {
  js: { parser: 'babel', plugins: ['babel', 'estree'] },
  jsx: { parser: 'babel', plugins: ['babel', 'estree'] },
  mjs: { parser: 'babel', plugins: ['babel', 'estree'] },
  cjs: { parser: 'babel', plugins: ['babel', 'estree'] },
  ts: { parser: 'typescript', plugins: ['typescript', 'estree'] },
  tsx: { parser: 'typescript', plugins: ['typescript', 'estree'] },
  mts: { parser: 'typescript', plugins: ['typescript', 'estree'] },
  cts: { parser: 'typescript', plugins: ['typescript', 'estree'] },
  json: { parser: 'json', plugins: ['babel', 'estree'] },
  jsonc: { parser: 'json', plugins: ['babel', 'estree'] },
  json5: { parser: 'json5', plugins: ['babel', 'estree'] },
  css: { parser: 'css', plugins: ['postcss'] },
  scss: { parser: 'scss', plugins: ['postcss'] },
  less: { parser: 'less', plugins: ['postcss'] },
  html: { parser: 'html', plugins: ['html', 'babel', 'estree', 'postcss'] },
  htm: { parser: 'html', plugins: ['html', 'babel', 'estree', 'postcss'] },
  vue: { parser: 'vue', plugins: ['html', 'babel', 'estree', 'postcss'] },
  md: { parser: 'markdown', plugins: ['markdown'] },
  markdown: { parser: 'markdown', plugins: ['markdown'] },
  yml: { parser: 'yaml', plugins: ['yaml'] },
  yaml: { parser: 'yaml', plugins: ['yaml'] },
  graphql: { parser: 'graphql', plugins: ['graphql'] },
  gql: { parser: 'graphql', plugins: ['graphql'] }
};

const loadPlugin = (name: string): Promise<any> => {
  switch (name) {
    case 'babel': return import(/* webpackChunkName: "prettier-babel" */ 'prettier/plugins/babel');
    case 'estree': return import(/* webpackChunkName: "prettier-estree" */ 'prettier/plugins/estree');
    case 'typescript': return import(/* webpackChunkName: "prettier-typescript" */ 'prettier/plugins/typescript');
    case 'postcss': return import(/* webpackChunkName: "prettier-postcss" */ 'prettier/plugins/postcss');
    case 'html': return import(/* webpackChunkName: "prettier-html" */ 'prettier/plugins/html');
    case 'markdown': return import(/* webpackChunkName: "prettier-markdown" */ 'prettier/plugins/markdown');
    case 'yaml': return import(/* webpackChunkName: "prettier-yaml" */ 'prettier/plugins/yaml');
    default: return import(/* webpackChunkName: "prettier-graphql" */ 'prettier/plugins/graphql');
  }
};

/** True when Prettier can format a file with this name. */
export function canFormat(filename: string): boolean {
  return Boolean(BY_EXTENSION[extensionOf(filename)]);
}

function extensionOf(filename: string): string {
  const dot = filename.lastIndexOf('.');
  return dot < 0 ? '' : filename.slice(dot + 1).toLowerCase();
}

/** The formatted text; throws with Prettier's message (usually a syntax error with its line) when the file does not parse. */
export async function formatCode(filename: string, content: string): Promise<string> {
  const config = BY_EXTENSION[extensionOf(filename)];
  if (!config) throw new Error('No formatter for this file type.');
  const [prettier, ...plugins] = await Promise.all([import(/* webpackChunkName: "prettier-core" */ 'prettier/standalone'), ...config.plugins.map(loadPlugin)]);
  return prettier.format(content, {
    parser: config.parser,
    plugins: plugins.map((plugin) => plugin.default || plugin),
    // Keep the file's own conventions where it has them: 2 spaces, single quotes only where already common is
    // Prettier's call; the defaults are the widely expected ones.
    printWidth: 100
  });
}
