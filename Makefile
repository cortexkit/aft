.PHONY: run-aft-search run-codegraph-replication bench-aft-search bench-codegraph-replication

run-aft-search bench-aft-search:
	docker compose -f benchmarks/aft-search/docker-compose.yml run --rm aft-search

run-codegraph-replication bench-codegraph-replication:
	docker compose -f benchmarks/codegraph-replication/docker-compose.yml run --rm codegraph-replication
