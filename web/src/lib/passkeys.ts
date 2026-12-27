/** The parts of the browser's passkey interface this app needs. */

export function toBase64Url(bytes: ArrayBuffer): string {
  let text = ''
  for (const byte of new Uint8Array(bytes)) text += String.fromCharCode(byte)
  return btoa(text).replaceAll('+', '-').replaceAll('/', '_').replaceAll('=', '')
}

export function fromBase64Url(text: string): Uint8Array<ArrayBuffer> {
  const plain = atob(text.replaceAll('-', '+').replaceAll('_', '/'))
  return Uint8Array.from(plain, (character) => character.charCodeAt(0))
}

export interface CreateOptions {
  challenge: string
  site: string
  user_id: string
  handle: string
  name: string
  algorithms: number[]
  existing: string[]
}

function explain(cause: unknown): Error {
  if (cause instanceof DOMException) {
    if (cause.name === 'InvalidStateError') {
      return new Error('This device already has a passkey for you.')
    }
    if (cause.name === 'NotAllowedError') {
      return new Error('The passkey was cancelled or timed out. Try again.')
    }
    if (cause.name === 'SecurityError') {
      return new Error('Passkeys do not work at this address. Open the server’s own address.')
    }
  }
  return cause instanceof Error ? cause : new Error('The passkey did not work.')
}

export async function createPasskey(options: CreateOptions) {
  try {
    const credential = (await navigator.credentials.create({
      publicKey: {
        // The browser signs this text as the challenge, so its bytes are the
        // decoded value and its report encodes them back to the same text.
        challenge: fromBase64Url(options.challenge),
        rp: { id: options.site, name: 'Postquay' },
        user: {
          id: fromBase64Url(options.user_id),
          name: options.handle,
          displayName: options.name,
        },
        pubKeyCredParams: options.algorithms.map((alg) => ({
          type: 'public-key',
          alg,
        })),
        excludeCredentials: options.existing.map((id) => ({
          type: 'public-key',
          id: fromBase64Url(id),
        })),
        authenticatorSelection: {
          residentKey: 'required',
          userVerification: 'required',
        },
        attestation: 'none',
      },
    })) as PublicKeyCredential
    const response = credential.response as AuthenticatorAttestationResponse
    const key = response.getPublicKey()
    if (!key) throw new Error('This passkey type is not supported.')
    return {
      id: toBase64Url(credential.rawId),
      client_data: toBase64Url(response.clientDataJSON),
      authenticator_data: toBase64Url(response.getAuthenticatorData()),
      algorithm: response.getPublicKeyAlgorithm(),
      public_key: toBase64Url(key),
    }
  } catch (cause) {
    throw explain(cause)
  }
}

export async function signWithPasskey(options: { challenge: string; site: string }) {
  try {
    const credential = (await navigator.credentials.get({
      publicKey: {
        challenge: fromBase64Url(options.challenge),
        rpId: options.site,
        userVerification: 'required',
      },
    })) as PublicKeyCredential
    const response = credential.response as AuthenticatorAssertionResponse
    return {
      id: toBase64Url(credential.rawId),
      client_data: toBase64Url(response.clientDataJSON),
      authenticator_data: toBase64Url(response.authenticatorData),
      signature: toBase64Url(response.signature),
    }
  } catch (cause) {
    throw explain(cause)
  }
}

/** A name the person will recognise in their list of passkeys. */
export function deviceName(): string {
  const agent = navigator.userAgent
  const system = /iPhone|iPad/.test(agent)
    ? 'iPhone or iPad'
    : /Android/.test(agent)
      ? 'Android'
      : /Mac/.test(agent)
        ? 'Mac'
        : /Windows/.test(agent)
          ? 'Windows PC'
          : /Linux/.test(agent)
            ? 'Linux PC'
            : 'Browser'
  return system
}
