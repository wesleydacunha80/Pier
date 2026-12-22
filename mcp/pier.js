// HTTP client for the Pier API. Every call carries the user's own API token,
// so Pier applies that user's roles; nothing here grants extra access.

const TIMEOUT_MS = 280_000;

export class PierError extends Error {
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

/** Joins path segments, escaping each one so an id can never change the route. */
export function route(...segments) {
  return segments
    .map((s) => {
      const text = String(s);
      if (text === '' || text === '.' || text === '..') {
        throw new PierError(`Identificador inválido: "${text}"`);
      }
      return '/' + encodeURIComponent(text);
    })
    .join('');
}

export class Pier {
  constructor(url, token) {
    this.base = url.replace(/\/+$/, '') + '/api/v1';
    this.token = token;
  }

  get(path, query, timeout) {
    return this.request('GET', path, { query, timeout });
  }

  async request(method, path, { query, body, timeout = TIMEOUT_MS } = {}) {
    const url = new URL(this.base + path);
    for (const [k, v] of Object.entries(query ?? {})) {
      if (v !== undefined && v !== null) url.searchParams.set(k, String(v));
    }

    let res;
    let text;
    try {
      res = await fetch(url, {
        method,
        headers: {
          Authorization: `Bearer ${this.token}`,
          Accept: 'application/json',
          'Accept-Language': 'pt-BR',
          ...(body !== undefined && { 'Content-Type': 'application/json' }),
        },
        body: body === undefined ? undefined : JSON.stringify(body),
        // The API never redirects; following one could leak the token.
        redirect: 'manual',
        signal: AbortSignal.timeout(timeout),
      });
      text = await res.text();
    } catch (e) {
      throw new PierError(connectionMessage(e, method));
    }

    if (res.status >= 300 && res.status < 400) {
      throw new PierError(
        `O Pier respondeu com um redirecionamento (HTTP ${res.status}). Confira se PIER_URL é o endereço final do painel, com https://.`,
        res.status,
      );
    }

    let data;
    try {
      data = text ? JSON.parse(text) : null;
    } catch {
      data = undefined;
    }

    if (!res.ok) {
      const detail = (data && data.error) || text.slice(0, 300) || `HTTP ${res.status}`;
      throw new PierError(statusMessage(res.status, detail), res.status);
    }
    if (data === undefined) {
      throw new PierError('A resposta não é JSON. Confira se PIER_URL aponta para o painel do Pier.');
    }
    return data;
  }
}

function statusMessage(status, detail) {
  switch (status) {
    case 401:
      return 'O Pier recusou o token: ele é inválido, foi revogado ou o usuário está inativo. Gere outro no painel e atualize PIER_TOKEN.';
    case 403:
      return `Seu perfil no Pier não permite esta ação. ${detail}`;
    case 429:
      return `O Pier limitou a frequência de chamadas. Espere alguns segundos. ${detail}`;
    default:
      return `O Pier respondeu HTTP ${status}: ${detail}`;
  }
}

function connectionMessage(e, method) {
  if (e.name === 'TimeoutError') {
    return method === 'GET'
      ? 'O Pier demorou demais para responder.'
      : 'O Pier demorou demais para responder. A ação pode ter continuado no servidor: consulte o estado antes de repetir.';
  }
  // Node puts the code in `cause`; Bun puts it on the error, or only in the message.
  const code = e.cause?.code ?? e.code ?? '';
  if (/CERT|SELF_SIGNED|UNABLE_TO_VERIFY/i.test(`${code} ${e.message}`)) {
    return `O certificado HTTPS do Pier não é confiável para esta máquina (${code || e.message}). Veja "Certificado autoassinado" no README do MCP.`;
  }
  return `Não foi possível conectar ao Pier (${code || e.message}). Confira PIER_URL e a rede.`;
}
