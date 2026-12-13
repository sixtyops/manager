ALTER TABLE armed_grants ADD COLUMN assertion_client_data_json BLOB;
ALTER TABLE armed_grants ADD COLUMN assertion_authenticator_data BLOB;
ALTER TABLE armed_grants ADD COLUMN assertion_signature BLOB;
ALTER TABLE armed_grants ADD COLUMN assertion_credential_id BLOB;
ALTER TABLE armed_grants ADD COLUMN assertion_challenge BLOB;
ALTER TABLE firmware_attempts ADD COLUMN grant_id INTEGER REFERENCES armed_grants(id);
