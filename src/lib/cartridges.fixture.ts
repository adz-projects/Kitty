// The engine's two built-in cartridges as `list_cartridges` returns them,
// for tests. Mirrors BigTinyV2/cartridges/*/cartridge.toml.

import type { CartridgeInfo } from './cartridges';

export const CRITIQUE: CartridgeInfo = {
  id: 'critique',
  version: '0.3.0',
  name: 'Critique',
  description: 'Deep developmental and peer-review critique of drafts.',
  builtin: true,
  shadowed: false,
  command: {
    name: 'critique',
    hint: 'a draft, and what you want from the critique',
    input: 'draft',
    default_request: 'Could you read this draft and tell me what most limits it?',
  },
  default_variant: 'default',
  variants: [
    { id: 'default', when: '', triggers: [], stages: [{ id: 'oneshot', tools: [] }] },
    {
      id: 'factcheck',
      when: 'the facts in the draft to be checked',
      triggers: ['fact-check', 'fact check'],
      stages: [{ id: 'oneshot', tools: ['lean_web_search'] }],
    },
  ],
  output_file: false,
};

export const DEEP_RESEARCH: CartridgeInfo = {
  id: 'deepresearch',
  version: '0.4.0',
  name: 'Deep research',
  description: 'Evidence-grounded investigation with a sourced report.',
  builtin: true,
  shadowed: false,
  command: { name: 'deepresearch', hint: 'a research question or brief', input: 'text' },
  default_variant: 'oneshot',
  variants: [
    {
      id: 'oneshot',
      when: '',
      triggers: [],
      stages: [{ id: 'oneshot', tools: ['lean_web_search', 'lean_web_scrape'] }],
    },
    {
      id: 'multishot',
      when: 'a multi-stage research run',
      triggers: ['multishot'],
      stages: [
        { id: 'wave1', tools: ['lean_web_search'] },
        { id: 'wave2', tools: ['lean_web_search'] },
        { id: 'write', tools: [] },
      ],
    },
  ],
  output_file: true,
};

export const CATALOG: CartridgeInfo[] = [CRITIQUE, DEEP_RESEARCH];
