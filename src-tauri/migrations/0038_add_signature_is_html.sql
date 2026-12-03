-- An HTML signature is pasted markup the editor must not rewrite: compose
-- carries it as one block, Settings only previews it. `body` holds the
-- sanitized fragment. 0 = an ordinary rich-text signature.
ALTER TABLE signatures ADD COLUMN is_html INTEGER NOT NULL DEFAULT 0;
