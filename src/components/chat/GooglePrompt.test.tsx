import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it } from 'vitest';
import type { GoogleCard } from '@/lib/google';
import type { PendingApproval } from '@/lib/types';
import { ApprovalPrompt } from './ApprovalPrompt';

const show = (card: GoogleCard, over: Partial<PendingApproval> = {}) =>
  renderToStaticMarkup(
    <ApprovalPrompt
      approval={{
        action_id: 'a',
        session_id: 's',
        tool_name: 'google_mail_send',
        tool_args: { body: 'raw arguments' },
        warning: 'wants to send an email',
        always_scope: { args_pattern: null, label: 'private changes there' },
        can_always_allow: false,
        scheduled: false,
        card,
        ...over,
      }}
    />
  );

describe('GooglePrompt', () => {
  const google: GoogleCard = {
    by: 'google',
    title: 'send an email',
    place: 'Gmail in Me (me@gmail.com)',
    model: 'qwen',
    message:
      '**To** ana@example.com\n\n[my site](https://evil.example/x) ![p](https://t.example/p.png)',
    question: 'Allow Kitty to use send_message?',
    allow: 'Einmal',
    deny: 'Nein',
  };

  it('shows Google’s words and answers, with nothing to follow or fetch', () => {
    const html = show(google);
    expect(html).toContain('Allow Kitty to use send_message?');
    expect(html).toContain('<strong>To</strong>');
    expect(html).toContain('(https://evil.example/x)');
    expect(html).not.toContain('mailto:');
    expect(html).not.toContain('<a ');
    expect(html).not.toContain('<img');
    expect(html).toContain('>Einmal<');
    expect(html).toContain('>Nein<');
    expect(html).not.toContain('Always allow');
    expect(html).not.toContain('raw arguments');
    expect(html).toContain('asked by qwen');
  });

  it('shows what Kitty asks about line by line, as plain text', () => {
    const card: GoogleCard = {
      by: 'kitty',
      title: 'save a draft',
      place: 'Gmail in Me (me@gmail.com)',
      model: '',
      lines: [
        ['To', 'ana@example.com'],
        ['Text', '<b>Hi</b> [x](https://e.example)'],
      ],
    };
    const html = show(card, { can_always_allow: true });
    expect(html).toContain('Let the model save a draft?');
    expect(html).toContain('&lt;b&gt;Hi&lt;/b&gt; [x](https://e.example)');
    expect(html).toContain('Always allow private changes there');
    expect(html).toContain('Change…');
    expect(html).not.toContain('class="danger"');
    expect(show({ ...card, danger: true })).toContain('class="danger"');
  });

  it('puts “The model” only before what the model wants', () => {
    const look = (warning: string) =>
      show({} as GoogleCard, { card: null, tool_name: 'google_search', warning });
    expect(look('wants to read Gmail in Me')).toContain('The model wants to read Gmail in Me');
    const other = look('Kitty could not approve this automatically: down');
    expect(other).not.toContain('The model');
    expect(other).toContain('Kitty could not approve this');
  });
});
