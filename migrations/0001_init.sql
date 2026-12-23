-- Tomato Live initial PostgreSQL 19 schema (matches CONTEXT.md invariants).

CREATE TABLE users (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    role TEXT NOT NULL CHECK (role IN ('customer', 'restaurant', 'rider', 'admin')),
    name TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE restaurants (
    id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    lat DOUBLE PRECISION NOT NULL CHECK (lat BETWEEN -90 AND 90),
    lng DOUBLE PRECISION NOT NULL CHECK (lng BETWEEN -180 AND 180)
);

CREATE TABLE riders (
    id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    capacity INT NOT NULL DEFAULT 2 CHECK (capacity > 0),
    active_order_count INT NOT NULL DEFAULT 0,
    CONSTRAINT chk_rider_capacity CHECK (active_order_count >= 0 AND active_order_count <= capacity)
);

CREATE TABLE orders (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    customer_id UUID NOT NULL REFERENCES users(id),
    restaurant_id UUID NOT NULL REFERENCES restaurants(id),
    rider_id UUID NULL REFERENCES riders(id),
    status TEXT NOT NULL CHECK (
        status IN ('PLACED', 'ACCEPTED', 'READY', 'PICKED_UP', 'DELIVERED', 'CANCELLED')
    ) DEFAULT 'PLACED',
    payment_status TEXT NOT NULL CHECK (
        payment_status IN ('PENDING', 'PAID', 'FAILED')
    ) DEFAULT 'PENDING',
    total DOUBLE PRECISION NOT NULL CHECK (total >= 0),
    items JSONB NOT NULL DEFAULT '[]'::jsonb,
    pickup_lat DOUBLE PRECISION NOT NULL CHECK (pickup_lat BETWEEN -90 AND 90),
    pickup_lng DOUBLE PRECISION NOT NULL CHECK (pickup_lng BETWEEN -180 AND 180),
    dropoff_lat DOUBLE PRECISION NOT NULL CHECK (dropoff_lat BETWEEN -90 AND 90),
    dropoff_lng DOUBLE PRECISION NOT NULL CHECK (dropoff_lng BETWEEN -180 AND 180),
    batched BOOLEAN NOT NULL DEFAULT FALSE,
    placed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    accepted_at TIMESTAMPTZ NULL,
    ready_at TIMESTAMPTZ NULL,
    assigned_at TIMESTAMPTZ NULL,
    picked_up_at TIMESTAMPTZ NULL,
    delivered_at TIMESTAMPTZ NULL,
    cancelled_at TIMESTAMPTZ NULL
);

CREATE INDEX idx_orders_ready_unassigned
    ON orders (ready_at)
    WHERE status = 'READY' AND rider_id IS NULL;

CREATE TABLE order_events (
    id BIGSERIAL PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    from_status TEXT NULL,
    to_status TEXT NOT NULL,
    actor_id UUID NULL,
    actor_role TEXT NULL,
    metadata JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_order_events_order_created
    ON order_events (order_id, created_at);

CREATE TABLE idempotency_keys (
    actor_id UUID NOT NULL,
    idempotency_key TEXT NOT NULL,
    request_hash TEXT NOT NULL,
    response_status INT NOT NULL,
    response_body JSONB NOT NULL,
    order_id UUID NOT NULL REFERENCES orders(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (actor_id, idempotency_key)
);

CREATE TABLE dispatch_offers (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
    rider_id UUID NOT NULL REFERENCES riders(id),
    status TEXT NOT NULL CHECK (
        status IN ('PENDING', 'ACCEPTED', 'EXPIRED', 'REJECTED', 'CANCELLED')
    ) DEFAULT 'PENDING',
    attempt_number INT NOT NULL DEFAULT 1 CHECK (attempt_number > 0),
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    responded_at TIMESTAMPTZ NULL
);

-- Critical ACID invariants enforced at schema level
CREATE UNIQUE INDEX uniq_accepted_offer_per_order
    ON dispatch_offers (order_id)
    WHERE status = 'ACCEPTED';

CREATE UNIQUE INDEX uniq_pending_offer_per_order
    ON dispatch_offers (order_id)
    WHERE status = 'PENDING';

CREATE INDEX idx_offers_rider_pending
    ON dispatch_offers (rider_id, expires_at)
    WHERE status = 'PENDING';

CREATE INDEX idx_offers_order_history
    ON dispatch_offers (order_id, rider_id);

CREATE TABLE processed_webhooks (
    event_id TEXT PRIMARY KEY,
    event_type TEXT NOT NULL,
    payload JSONB NOT NULL,
    processed_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE support_classifications (
    id BIGSERIAL PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES orders(id),
    question TEXT NOT NULL,
    answer TEXT NOT NULL,
    delay_reason TEXT NOT NULL,
    facts_snapshot JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
