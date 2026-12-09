#!/bin/sh
# Server ground truth for the counterexamples in counterexamples.rs: asks real
# PostgreSQL, MySQL and SQL Server how they read each input. Each input is sent as ONE
# query text, which is how Tusk sends a single parsed item. Not run by any test or CI;
# it starts throwaway containers from images the conformance suite already uses.
#
#   sh src-tauri/src/safety_props/server-ground-truth.sh
#
# Results on 2026-12-09 (postgres:16, mysql:8, mssql/server:2022-latest):
#   PostgreSQL: the DROP after an E'' string, a nested comment or an x$t$ identifier
#     ran; with default_transaction_read_only=on the server refused it.
#   MySQL: under SET SESSION TRANSACTION READ ONLY, both INTO OUTFILE inputs wrote
#     their files; an INSERT on the same session failed with ER 1792.
#   SQL Server: SELECT 1 EXEC('DROP TABLE t') dropped t.
set -u
export MSYS_NO_PATHCONV=1   # Git Bash: do not rewrite /opt/... and /tmp/... arguments
BS=$(printf '\134')         # one backslash, spelled so no shell or tool collapses it

cleanup() { docker rm -f tuskgt-pg tuskgt-my tuskgt-ms >/dev/null 2>&1; }
trap cleanup EXIT
docker run -d --rm --name tuskgt-pg -e POSTGRES_PASSWORD=test postgres:16 >/dev/null
docker run -d --rm --name tuskgt-my -e MYSQL_ROOT_PASSWORD=test -e MYSQL_DATABASE=test mysql:8 >/dev/null
docker run -d --rm --name tuskgt-ms -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD=Test_Pass_123 \
  mcr.microsoft.com/mssql/server:2022-latest >/dev/null

until docker exec tuskgt-pg pg_isready -U postgres >/dev/null 2>&1; do sleep 2; done
until docker exec tuskgt-my mysqladmin -uroot -ptest ping 2>/dev/null | grep -q alive; do sleep 3; done
sleep 5
until docker exec tuskgt-ms /opt/mssql-tools18/bin/sqlcmd -C -S localhost -U sa \
  -P Test_Pass_123 -Q "SELECT 1" >/dev/null 2>&1; do sleep 3; done

pg() { docker exec "$@" 2>&1 | tr '\n' ' '; echo; }
pgq() { pg tuskgt-pg psql -U postgres -qAt -c "$1"; }
table_t() { pgq "select count(*) from pg_tables where tablename = 't'"; }

echo "== PostgreSQL =="
for sql in \
  "select E'${BS}${BS}${BS}''; drop table t; --'" \
  "select 1 /* /* */ ' */; drop table t; --'" \
  "select 1 as x\$t\$; drop table t; -- \$t\$"; do
  pgq "create table if not exists t(x int)" >/dev/null
  pgq "$sql" >/dev/null
  echo "t left after <$sql>: $(table_t)"
done
pgq "create table if not exists t(x int)" >/dev/null
echo "read-only session: $(pg -e PGOPTIONS='-c default_transaction_read_only=on' tuskgt-pg \
  psql -U postgres -qAt -c "select E'${BS}${BS}${BS}''; drop table t; --'")"
echo "t left: $(table_t)"

echo "== MySQL (SET SESSION TRANSACTION READ ONLY, as Tusk sets it) =="
D=$(docker exec tuskgt-my mysql -uroot -ptest -N -e "select @@secure_file_priv" 2>/dev/null | tr -d '\r')
my() { docker exec tuskgt-my mysql -uroot -ptest test -N -e "SET SESSION TRANSACTION READ ONLY; $1" 2>&1 | grep -v Warning; }
my "SELECT 1 --1 INTO OUTFILE '${D}a.txt'"
my "SELECT 1 AS a\$t\$ INTO OUTFILE '${D}b.txt' -- \$t\$"
my "INSERT INTO nosuch VALUES (1)"
docker exec tuskgt-my sh -c "ls -l ${D}"

echo "== SQL Server =="
ms() { docker exec tuskgt-ms /opt/mssql-tools18/bin/sqlcmd -C -S localhost -U sa -P Test_Pass_123 -h -1 -Q "$1" 2>&1 | tr '\n' ' '; echo; }
ms "CREATE TABLE t(x int)" >/dev/null
ms "SELECT 1 EXEC('DROP TABLE t')" >/dev/null
echo "t left: $(ms "SET NOCOUNT ON; SELECT COUNT(*) FROM sys.tables WHERE name = 't'")"
