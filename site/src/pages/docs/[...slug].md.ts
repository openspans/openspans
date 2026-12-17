import type { APIRoute, GetStaticPaths } from 'astro';
import { getCollection } from 'astro:content';

/** Every docs page as Markdown at its own URL plus `.md`, for agents and the Markdown link. */
export const getStaticPaths = (async () => {
  const pages = await getCollection('docs');

  return pages.map((page) => ({
    params: {
      slug: page.id === 'docs' ? 'index' : page.id.replace(/^docs\//, ''),
    },
    props: { title: page.data.title, body: page.body ?? '' },
  }));
}) satisfies GetStaticPaths;

export const GET: APIRoute = ({ props }) =>
  new Response(`# ${props.title}\n\n${props.body}`, {
    headers: { 'Content-Type': 'text/markdown; charset=utf-8' },
  });
