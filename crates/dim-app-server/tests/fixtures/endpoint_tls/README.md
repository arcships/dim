Test fixtures for the endpoint-link TLS tests. Everything here is a
throwaway test identity, never a secret: the private keys guard nothing.

- `ca.pem`: the test certificate authority.
- `server.pem` / `server-key.pem`: the kernel listener's certificate
  (CN=localhost, SAN `localhost` and `127.0.0.1`), signed by the CA.
- `client.pem` / `client-key.pem`: the endpoint's client certificate for
  certificate-fingerprint admission, signed by the CA.
- `ca2.pem`: a second, unrelated CA. Nothing valid chains to it; tests
  use it as the wrong trust root.

The CA private keys are not kept: they signed once at generation time,
no test needs them, and anything that must not be able to sign should
not have the means. Regeneration below creates them transiently in this
directory; delete them with the last command.

Regeneration (run in this directory), matching the originals:

    openssl genrsa -out ca-key.pem 2048
    openssl req -x509 -new -nodes -key ca-key.pem -sha256 -days 36500 \
        -subj "/CN=dim-endpoint-test-ca" -out ca.pem
    openssl genrsa -out server-key.pem 2048
    openssl req -new -key server-key.pem -subj "/CN=localhost" \
        -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" -out server.csr
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca-key.pem \
        -CAcreateserial -days 36500 -copy_extensions copy -out server.pem
    openssl genrsa -out client-key.pem 2048
    openssl req -new -key client-key.pem -subj "/CN=dim-test-endpoint" -out client.csr
    openssl x509 -req -in client.csr -CA ca.pem -CAkey ca-key.pem \
        -CAcreateserial -days 36500 -out client.pem
    openssl genrsa -out ca2-key.pem 2048
    openssl req -x509 -new -nodes -key ca2-key.pem -sha256 -days 36500 \
        -subj "/CN=dim-endpoint-test-ca-two" -out ca2.pem
    rm -f server.csr client.csr ca.srl ca-key.pem ca2-key.pem
