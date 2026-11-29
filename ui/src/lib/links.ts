// Where the title-bar FAQ button leads: the FAQ on the site, in the interface's language.
// One place, so the address can't drift.
import type { Lang } from './i18n.svelte';

export const faqUrl = (lang: Lang) => `https://scarletjess77.github.io/kova/faq.html?lang=${lang}`;
