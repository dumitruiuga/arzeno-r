//@ts-check
'use strict';

const path = require('path');
const webpack = require('webpack');

/** Copies the web UI's HTML and the icon next to its bundle (out/web/index.html, out/web/assets/icon.png). */
class CopyWebAssetsPlugin {
  /** @param {import('webpack').Compiler} compiler */
  apply(compiler) {
    const fs = require('fs');
    const { RawSource } = compiler.webpack.sources;
    compiler.hooks.thisCompilation.tap('CopyWebAssets', (compilation) => {
      compilation.hooks.processAssets.tap({ name: 'CopyWebAssets', stage: compiler.webpack.Compilation.PROCESS_ASSETS_STAGE_ADDITIONAL }, () => {
        for (const [from, to] of [['src/web/index.html', 'index.html'], ['media/icon.png', 'assets/icon.png'], ['media/logo.svg', 'assets/logo.svg'], ['src/web/manifest.webmanifest', 'assets/manifest.webmanifest']]) {
          const source = path.resolve(__dirname, from);
          if (!fs.existsSync(source)) continue;
          compilation.fileDependencies.add(source);
          compilation.emitAsset(to, new RawSource(fs.readFileSync(source)));
        }
      });
    });
  }
}

/**
 * File and folder icons of the Material Icon Theme (MIT, the VS Code extension's own npm package): every SVG goes to
 * out/web/assets/icons/, with a compact manifest (extension, file name and folder name → icon) and the licence.
 * The page fetches the manifest once and each icon only when a file of that kind is shown.
 */
const MATERIAL_ICONS_VERSION = require('material-icon-theme/package.json').version;

class MaterialIconsPlugin {
  /** @param {import('webpack').Compiler} compiler */
  apply(compiler) {
    const fs = require('fs');
    const { RawSource } = compiler.webpack.sources;
    const root = path.dirname(require.resolve('material-icon-theme/package.json'));
    compiler.hooks.thisCompilation.tap('MaterialIcons', (compilation) => {
      compilation.hooks.processAssets.tap({ name: 'MaterialIcons', stage: compiler.webpack.Compilation.PROCESS_ASSETS_STAGE_ADDITIONAL }, () => {
        const theme = JSON.parse(fs.readFileSync(path.join(root, 'dist', 'material-icons.json'), 'utf8'));
        const files = new Map();
        const icon = (name) => {
          const definition = theme.iconDefinitions[name];
          if (!definition) return undefined;
          const file = path.basename(definition.iconPath, '.svg');
          files.set(file, path.join(root, 'dist', definition.iconPath));
          return file;
        };
        const map = (table) => Object.fromEntries(Object.entries(table || {}).map(([key, name]) => [key.toLowerCase(), icon(name)]).filter(([, file]) => file));
        const pick = (part) => ({
          fileExtensions: map(part.fileExtensions),
          fileNames: map(part.fileNames),
          folderNames: map(part.folderNames),
          folderNamesExpanded: map(part.folderNamesExpanded),
          languageIds: map(part.languageIds)
        });
        const manifest = {
          file: icon(theme.file),
          folder: icon(theme.folder),
          folderExpanded: icon(theme.folderExpanded),
          ...pick(theme),
          light: pick(theme.light || {})
        };
        // Named after the theme version, so browsers may keep it (and the icons) for a week.
        compilation.emitAsset(`assets/icons/manifest-${MATERIAL_ICONS_VERSION}.json`, new RawSource(JSON.stringify(manifest)));
        for (const [file, source] of files) compilation.emitAsset(`assets/icons/${file}.svg`, new RawSource(fs.readFileSync(source)));
        compilation.emitAsset('assets/icons/LICENSE.txt', new RawSource(fs.readFileSync(path.join(root, 'LICENSE'))));
      });
    });
  }
}

/** @type import('webpack').Configuration — the browser UI of the self-hosted server. */
const webUiConfig = {
  name: 'web-ui',
  target: 'web',
  mode: 'production',
  devtool: false, // production: no source maps (they would ship the TypeScript source)
  entry: { web: './src/web/main.tsx' },
  // The editor (CodeMirror and its languages) is a separate chunk, loaded when the first file opens.
  output: { path: path.resolve(__dirname, '../web'), publicPath: '/', filename: 'assets/[name].js', chunkFilename: 'assets/[name].[contenthash:8].js', clean: true },
  resolve: { extensions: ['.ts', '.js', '.tsx'] },
  module: {
    rules: [
      // ES modules, so import() becomes a chunk webpack loads on demand.
      { test: /\.tsx?$/, exclude: /node_modules/, use: [{ loader: 'ts-loader', options: { compilerOptions: { module: 'esnext', moduleResolution: 'node' } } }] },
      { test: /\.css$/, use: ['style-loader', 'css-loader'] }
    ]
  },
  performance: { hints: false },
  plugins: [new CopyWebAssetsPlugin(), new MaterialIconsPlugin(), new webpack.DefinePlugin({ __MATERIAL_ICONS_VERSION__: JSON.stringify(MATERIAL_ICONS_VERSION) })]
};


module.exports = webUiConfig;
