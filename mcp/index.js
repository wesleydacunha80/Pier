#!/usr/bin/env bun
// MCP server (stdio) for Pier. stdout belongs to the protocol: log to stderr.

import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { Pier } from './pier.js';
import { createServer } from './server.js';

function fail(message) {
  console.error(`pier-mcp: ${message}`);
  process.exit(1);
}

const { PIER_URL, PIER_TOKEN, PIER_READ_ONLY } = process.env;
if (!PIER_URL) fail('defina PIER_URL, por exemplo https://painel.exemplo.com:8443');
if (!PIER_TOKEN) fail('defina PIER_TOKEN com o seu token de API do Pier');

let url;
try {
  url = new URL(PIER_URL);
} catch {
  fail('PIER_URL não é um endereço válido');
}
if (!['http:', 'https:'].includes(url.protocol)) fail('PIER_URL deve começar com https://');
if (url.protocol === 'http:' && !['localhost', '127.0.0.1', '[::1]'].includes(url.hostname)) {
  console.error('pier-mcp: aviso: PIER_URL usa http://, então o token viaja sem criptografia');
}

const { server, refreshProfile } = createServer(new Pier(PIER_URL, PIER_TOKEN), {
  readOnly: /^(1|true|sim)$/i.test(PIER_READ_ONLY ?? ''),
});

// Before connecting, so the first tool list already matches the profile.
await refreshProfile().catch((e) => console.error(`pier-mcp: ${e.message}`));
await server.connect(new StdioServerTransport());
