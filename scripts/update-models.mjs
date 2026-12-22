// Rebuilds src/provider/models.json from the model catalog of an installed pi-ai package (MIT).
//
//   node scripts/update-models.mjs <path to @earendil-works/pi-ai>
//
// Claude models are not taken from there: src/provider/catalog.rs lists them.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const PROVIDERS = [
  'openai', 'xai', 'google', 'deepseek', 'mistral', 'groq', 'cerebras', 'moonshotai', 'zai', 'openrouter',
];
const LEVELS = ['low', 'medium', 'high', 'xhigh', 'max'];
const SKIP = /realtime|-live|-image|image-|deep-research|computer-use|^gpt-4$|embedding|-tts|voxtral|:free$/;

const root = process.argv[2];
if (!root) {
  console.error('usage: node scripts/update-models.mjs <path to @earendil-works/pi-ai>');
  process.exit(2);
}

function efforts(provider, model) {
  if (!model.reasoning || model.compat?.supportsReasoningEffort === false) return undefined;
  // Its Chat Completions endpoint has no documented effort setting.
  if (provider === 'mistral') return undefined;
  const map = {};
  for (const level of LEVELS) {
    const mapped = model.thinkingLevelMap?.[level];
    if (mapped === null) continue;
    if (mapped === undefined && (level === 'xhigh' || level === 'max')) continue;
    // Google's native names are upper case, those of its OpenAI-compatible endpoint are not.
    map[level] = (mapped ?? level).toLowerCase();
  }
  return map;
}

const cost = (c) => [c.input, c.output, c.cacheRead, c.cacheWrite];
const out = {};
for (const provider of PROVIDERS) {
  const file = path.join(root, 'dist', 'providers', `${provider}.models.js`);
  const module = await import(pathToFileURL(file).href);
  const models = Object.values(module).flatMap((value) => Object.values(value));
  out[provider] = {};
  for (const model of models.sort((a, b) => (a.id < b.id ? -1 : 1))) {
    if (SKIP.test(model.id)) continue;
    // Claude has its own provider with full support.
    if (provider === 'openrouter' && model.id.startsWith('anthropic/') && !/5|4\.[678]/.test(model.id)) continue;
    const tier = model.cost.tiers?.[0];
    out[provider][model.id] = {
      name: model.name,
      context: model.contextWindow,
      output: model.maxTokens,
      cost: cost(model.cost),
      ...(tier ? { long: [tier.inputTokensAbove, ...cost(tier)] } : {}),
      ...(model.input.includes('image') ? { images: true } : {}),
      ...(model.reasoning ? { reasoning: true } : {}),
      ...(efforts(provider, model) ? { efforts: efforts(provider, model) } : {}),
    };
  }
}

const lines = Object.entries(out).map(([provider, models]) => {
  const rows = Object.entries(models).map(([id, model]) => `    ${JSON.stringify(id)}: ${JSON.stringify(model)}`);
  return `  ${JSON.stringify(provider)}: {\n${rows.join(',\n')}\n  }`;
});
const target = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'src', 'provider', 'models.json');
fs.writeFileSync(target, `{\n${lines.join(',\n')}\n}\n`);
for (const [provider, models] of Object.entries(out)) console.log(provider, Object.keys(models).length);
