# F-097 working review, pass 2

Reviewed the passkey challenge subject and immutable decision transaction. The passkey fixture verified the request and choice are both bound and the signed proof is consumed once. The signer uses owner-only storage, and the decision carries its exact signed bytes and public verifier key. The decision, channel event and pending role delivery are written together.

The CLI process fixture verified exit 11, rejection, delivery after restart, another-scope signature refusal and identical request replay. The browser fixture approved and rejected with password proof. The Web page tests confirmed the chosen result travels with fresh proof.

Verdict: clean
