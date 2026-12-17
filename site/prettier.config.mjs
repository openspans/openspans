/** leader0-site's settings, minus the React and Tailwind plugins. */
/** @type {import('prettier').Config} */
const config = {
  tabWidth: 2,
  useTabs: false,
  semi: true,
  printWidth: 80,
  singleQuote: true,
  arrowParens: 'always',
  plugins: ['prettier-plugin-astro'],
  overrides: [
    { files: '*.astro', options: { parser: 'astro' } },
    // (YAML in the docs stays as an operator writes it, as in examples/)
    { files: '*.md', options: { embeddedLanguageFormatting: 'off' } },
  ],
};

export default config;
