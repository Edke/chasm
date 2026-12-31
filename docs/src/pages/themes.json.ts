import { themes } from '../components/landing/themes';

// Apart from the front page, which loads it once someone reaches for the themes.
export const GET = () => new Response(JSON.stringify(themes), { headers: { 'Content-Type': 'application/json' } });
