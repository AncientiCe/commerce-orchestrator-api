-- Checkouts paused for 3DS2 authentication: the original request and the
-- outcome the checkout currently stands at (the pause, then the final result).
CREATE TABLE IF NOT EXISTS checkout_authentication (
  cart_id TEXT PRIMARY KEY,
  record JSONB NOT NULL
);
