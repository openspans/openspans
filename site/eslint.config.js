import eslint from '@eslint/js';
import astro from 'eslint-plugin-astro';
import { defineConfig } from 'eslint/config';
import globals from 'globals';
import tsEslint from 'typescript-eslint';

/** leader0-site's rules, minus React. */
export default defineConfig(
  { ignores: ['dist', '.astro', 'node_modules', 'public'] },
  eslint.configs.recommended,
  tsEslint.configs.recommended,
  {
    rules: {
      'no-restricted-syntax': [
        'error',
        {
          selector: "CallExpression[callee.property.name='reverse']",
          message: 'Use .toReversed(): .reverse() mutates the array.',
        },
        {
          selector: "CallExpression[callee.property.name='sort']",
          message: 'Use .toSorted(): .sort() mutates the array.',
        },
        {
          selector: "CallExpression[callee.property.name='splice']",
          message: 'Use .toSpliced(): .splice() mutates the array.',
        },
      ],
    },
  },
  astro.configs.recommended,
  {
    files: ['*.{js,mjs}', 'scripts/**/*.{js,mjs}'],
    languageOptions: { globals: globals.node },
  },
);
