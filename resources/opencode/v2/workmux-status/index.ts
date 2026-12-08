import { createConnection } from 'node:net';
import { join } from 'node:path';
import { Plugin } from '@opencode/plugin';

// The server is shared across TUIs: identify the sender by the tool call's
// native session ID, never by the server's environment or current directory.
export function lodgeRequest(request: object): Promise<unknown> {
  const socket = process.env.XDG_RUNTIME_DIR
    ? join(process.env.XDG_RUNTIME_DIR, 'lodge', 'daemon.sock')
    : `/tmp/lodge-${process.getuid?.()}/daemon.sock`;
  return new Promise((resolve, reject) => {
    const connection = createConnection(socket);
    let data = '';
    let bytes = 0;
    connection.setEncoding('utf8');
    connection.setTimeout(22_000);
    connection.on('connect', () => connection.write(JSON.stringify(request) + '\n'));
    connection.on('data', (chunk) => {
      data += chunk;
      bytes += Buffer.byteLength(chunk);
      if (bytes > 4 * 1024 * 1024) {
        connection.destroy();
        reject(new Error('Lodge response exceeded its size limit; message outcome may be uncertain. Do not retry automatically.'));
      } else if (data.includes('\n')) {
        connection.end();
        try {
          const response = JSON.parse(data.slice(0, data.indexOf('\n')));
          if (!response.ok) reject(new Error(response.error ?? 'Lodge request failed'));
          else resolve(response.result);
        } catch { reject(new Error('Invalid Lodge response; message outcome may be uncertain. Do not retry automatically.')); }
      }
    });
    connection.on('timeout', () => {
      connection.destroy();
      reject(new Error('Lodge request timed out; message outcome may be uncertain. Do not retry automatically.'));
    });
    connection.on('error', (error) => reject(new Error(`Lodge connection failed: ${error.message}; message outcome may be uncertain. Do not retry automatically.`)));
    connection.on('end', () => {
      if (!data.includes('\n')) reject(new Error('Lodge connection closed; message outcome may be uncertain. Do not retry automatically.'));
    });
  });
}

export default Plugin.define({
  id: 'workmux.status.server',
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: 'lodge_discover',
        description: 'List saved Lodge agents, their project memory IDs, projects, and running sessions. @agent:NAME, @agent-all:NAME and @PROJECT/NAME mean consult; @session:ID or alias means message that session.',
        input: { type: 'object', properties: {}, additionalProperties: false },
        options: { codemode: false },
        execute: async (_input, context) => ({
          content: JSON.stringify(await lodgeRequest({ type: 'communication_discover', native_session: context.sessionID })),
        }),
      });
      editor.add({
        name: 'lodge_consult',
        description: 'Use for @agent:NAME, @agent-all:NAME, or @PROJECT/NAME: consult the saved agent in a fresh OpenCode child. Pass the user’s exact full reference unchanged as agent, including its prefix and project ID; never substitute a bare name or different scope. @agent:NAME loads global and current project memory; @agent-all:NAME loads global and all project memories; @PROJECT/NAME loads global and that registered project’s memory. The child stays in the current workspace. Never use lodge_send for these references. Include relevant context in task. The child reports back asynchronously.',
        input: {
          type: 'object',
          properties: { agent: { type: 'string', description: 'Exact full reference from the user: @agent:NAME, @agent-all:NAME, or @PROJECT/NAME. Preserve it unchanged.' }, task: { type: 'string' } },
          required: ['agent', 'task'],
          additionalProperties: false,
        },
        options: { codemode: false },
        execute: async (input, context) => {
          if (!context.sessionID) throw new Error('Cannot identify the requesting OpenCode session');
          const { agent, task } = input as { agent: string; task: string };
          if (agent.startsWith('@session:')) throw new Error('Session references are for messaging with lodge_send, not consultation');
          if (!agent.startsWith('@')) throw new Error('Pass the exact full agent reference from the user, including @agent:, @agent-all:, or @PROJECT/; never omit or change its scope');
          if (!task.trim() || task.length > 16 * 1024) throw new Error('Consultation task must be non-empty and at most 16 KiB');
          await ctx.permission.assert({
            sessionID: context.sessionID, agent: context.agent,
            source: { type: 'tool', messageID: context.messageID, id: context.id },
            action: 'subagent', resources: [agent], save: [agent],
          });
          const prepared = await lodgeRequest({
            type: 'consultation_prepare', native_session: context.sessionID, agent,
          }) as { agent: string; scope: string; project_id: string | null; instructions: string };
          const child = await ctx.session.create({
            parentID: context.sessionID, title: `Consult ${agent}`, agent: 'general',
          });
          try {
            const instructions = `${prepared.instructions}

This is a consultation, not a Lodge-managed session. Do not submit memory proposals or send Lodge messages from this child; report your answer to the parent instead.`;
            const characters = Array.from(instructions);
            for (let offset = 0; offset < characters.length; offset += 16_000) {
              const index = offset / 16_000;
              await ctx.session.instructions.entry.put({
                sessionID: child.id,
                key: characters.length <= 16_000 ? 'lodge.identity' : `lodge.identity.${String(index).padStart(4, '0')}`,
                value: characters.slice(offset, offset + 16_000).join(''),
              });
            }
          } catch (error) {
            await ctx.session.remove({ sessionID: child.id }).catch(() => {});
            throw error;
          }
          try {
            await ctx.session.prompt({ sessionID: child.id, text: task });
          } catch {
            throw new Error(`Consultation outcome is uncertain for ${child.id}; do not retry automatically.`);
          }
          return { content: JSON.stringify({ status: 'started', reference: agent, scope: prepared.scope, project_id: prepared.project_id, agent: prepared.agent, session: child.id }) };
        },
      });
      editor.add({
        name: 'lodge_send',
        description: 'Send only to an exact running @session:ID or @session:alias, never an agent reference. Use lodge_discover to find sessions. Set reply_requested when an answer is needed; replies set it false. Accepted means queued, not completed; never retry an uncertain outcome automatically.',
        input: {
          type: 'object',
          properties: { target: { type: 'string' }, text: { type: 'string' }, reply_requested: { type: 'boolean' } },
          required: ['target', 'text'],
          additionalProperties: false,
        },
        options: { codemode: false },
        execute: async (input, context) => {
          if (!context.sessionID) throw new Error('Cannot identify the sending OpenCode session');
          const { target, text, reply_requested = false } = input as { target: string; text: string; reply_requested?: boolean };
          if (!target.startsWith('@session:')) throw new Error('Messages require an @session:ID or @session:alias; use lodge_consult for agent references');
          return { content: JSON.stringify(await lodgeRequest({
            type: 'communication_send', native_session: context.sessionID, target, text, reply_requested,
          })) };
        },
      });
    });
  },
});
