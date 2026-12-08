import { expect, mock, test } from 'bun:test';
import { mkdtemp, mkdir, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

mock.module('@opencode/plugin', () => ({ Plugin: { define: (definition: unknown) => definition } }));
const { default: plugin, lodgeRequest } = await import('../resources/opencode/v2/workmux-status/index');

test('daemon responses preserve UTF-8 split across socket chunks', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'lodge-utf8-'));
  const previous = process.env.XDG_RUNTIME_DIR;
  process.env.XDG_RUNTIME_DIR = dir;
  await mkdir(join(dir, 'lodge'));
  const server = createServer((socket) => {
    socket.on('data', () => {
      const message = Buffer.from(JSON.stringify({ ok: true, result: '😀' }) + '\n');
      const split = message.indexOf(Buffer.from('😀')) + 2;
      socket.write(message.subarray(0, split));
      setTimeout(() => socket.end(message.subarray(split)), 10);
    });
  });
  try {
    await new Promise<void>((resolve) => server.listen(join(dir, 'lodge', 'daemon.sock'), resolve));
    expect(await lodgeRequest({ type: 'test' })).toBe('😀');
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    if (previous === undefined) delete process.env.XDG_RUNTIME_DIR;
    else process.env.XDG_RUNTIME_DIR = previous;
    await rm(dir, { recursive: true, force: true });
  }
});

test('Lodge tools route the native sender session through the daemon', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'lodge-plugin-'));
  const previous = process.env.XDG_RUNTIME_DIR;
  process.env.XDG_RUNTIME_DIR = dir;
  await mkdir(join(dir, 'lodge'));
  const requests: any[] = [];
  const server = createServer((socket) => {
    socket.on('data', (data) => {
      requests.push(JSON.parse(data.toString()));
      const request = requests.at(-1);
      const result = request.type === 'consultation_prepare'
        ? { agent: 'reviewer', instructions: request.agent === '@agent-all:reviewer'
          ? '😀'.repeat(17_000) : 'identity and project memory' }
        : { status: 'accepted' };
      socket.end(JSON.stringify({ ok: true, result }) + '\n');
    });
  });
  try {
    await new Promise<void>((resolve) => server.listen(join(dir, 'lodge', 'daemon.sock'), resolve));
    const tools: any[] = [];
    const operations: any[] = [];
    await plugin.setup({
      tool: { transform: async (fn: any) => fn({ add: (tool: any) => tools.push(tool) }) },
      permission: { assert: async (value: any) => operations.push(['permission', value]) },
      session: {
        create: async (value: any) => { operations.push(['create', value]); return { id: 'ses_child' }; },
        instructions: { entry: { put: async (value: any) => operations.push(['identity', value]) } },
        prompt: async (value: any) => operations.push(['prompt', value]),
      },
    } as any);
    const context = { sessionID: 'ses_sender' };
    await tools.find((tool) => tool.name === 'lodge_discover').execute({}, context);
    const result = await tools.find((tool) => tool.name === 'lodge_send').execute(
      { target: '@session:recipient', text: 'hello' }, context,
    );
    expect(requests).toEqual([
      { type: 'communication_discover', native_session: 'ses_sender' },
      { type: 'communication_send', native_session: 'ses_sender', target: '@session:recipient', text: 'hello', reply_requested: false },
    ]);
    expect(JSON.parse(result.content).status).toBe('accepted');
    await expect(tools.find((tool) => tool.name === 'lodge_send').execute(
      { target: '@session:recipient', text: 'hello' }, {},
    )).rejects.toThrow('Cannot identify the sending OpenCode session');
    expect(requests).toHaveLength(2);
    const consult = await tools.find((tool) => tool.name === 'lodge_consult').execute(
      { agent: '@agent:reviewer', task: 'Review this' }, context,
    );
    expect(requests[2]).toEqual({ type: 'consultation_prepare', native_session: 'ses_sender', agent: '@agent:reviewer' });
    expect(operations.map(([name]) => name)).toEqual(['permission', 'create', 'identity', 'prompt']);
    expect(operations[1][1]).toMatchObject({ parentID: 'ses_sender', agent: 'general' });
    expect(operations[2][1]).toMatchObject({ sessionID: 'ses_child', key: 'lodge.identity' });
    expect(operations[2][1].value).toContain('identity and project memory');
    expect(operations[3][1]).toEqual({ sessionID: 'ses_child', text: 'Review this' });
    expect(JSON.parse(consult.content)).toMatchObject({ status: 'started', session: 'ses_child' });
    await expect(tools.find((tool) => tool.name === 'lodge_send').execute(
      { target: '@agent:reviewer', text: 'Please answer' }, context,
    )).rejects.toThrow('Messages require an @session:');
    await expect(tools.find((tool) => tool.name === 'lodge_consult').execute(
      { agent: '@session:recipient', task: 'Review this' }, context,
    )).rejects.toThrow('Session references are for messaging');
    await expect(tools.find((tool) => tool.name === 'lodge_consult').execute(
      { agent: 'reviewer', task: 'Review this' }, context,
    )).rejects.toThrow('exact full agent reference');
    await tools.find((tool) => tool.name === 'lodge_consult').execute(
      { agent: '@publication/reviewer', task: 'Review this' }, context,
    );
    expect(requests[3]).toMatchObject({ type: 'consultation_prepare', agent: '@publication/reviewer' });
    await tools.find((tool) => tool.name === 'lodge_send').execute(
      { target: '@session:recipient', text: 'Please answer', reply_requested: true }, context,
    );
    expect(requests[4].reply_requested).toBe(true);
    const before = operations.length;
    await tools.find((tool) => tool.name === 'lodge_consult').execute(
      { agent: '@agent-all:reviewer', task: 'Review all memories' }, context,
    );
    const entries = operations.slice(before).filter(([name]) => name === 'identity').map(([, value]) => value);
    expect(entries.map((entry) => entry.key)).toEqual(['lodge.identity.0000', 'lodge.identity.0001']);
    expect(entries.map((entry) => entry.value).join('')).toContain('😀'.repeat(17_000));
    expect(operations.slice(before).find(([name]) => name === 'create')[1].title).toBe('Consult @agent-all:reviewer');
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    if (previous === undefined) delete process.env.XDG_RUNTIME_DIR;
    else process.env.XDG_RUNTIME_DIR = previous;
    await rm(dir, { recursive: true, force: true });
  }
});
