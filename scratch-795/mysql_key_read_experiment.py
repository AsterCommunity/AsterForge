"""KeyOrdered key-read experiments on MySQL 8.4 (#795 review). Two sessions, interleaved."""
import sys, time, pymysql
port=int(sys.argv[1])
def conn():
    c=pymysql.connect(host='127.0.0.1',port=port,user='root',password='rootpass',database='ko',autocommit=True)
    return c
def q(c,sql):
    with c.cursor() as cur:
        cur.execute(sql); 
        try: return cur.fetchall()
        except Exception: return None
setup=pymysql.connect(host='127.0.0.1',port=port,user='root',password='rootpass',autocommit=True)
q(setup,"DROP DATABASE IF EXISTS ko"); q(setup,"CREATE DATABASE ko")
setup.select_db('ko')
def reset():
    q(setup,"DROP TABLE IF EXISTS ident"); q(setup,"DROP TABLE IF EXISTS other")
    q(setup,"CREATE TABLE ident (id BIGINT PRIMARY KEY AUTO_INCREMENT, provider_id BIGINT NOT NULL, account_id BIGINT NOT NULL, KEY by_provider (provider_id), KEY by_account (account_id))")
    q(setup,"CREATE TABLE other (id BIGINT PRIMARY KEY)")
    q(setup,"INSERT INTO other VALUES (1)")
    q(setup,"INSERT INTO ident (provider_id, account_id) VALUES (1, 10), (2, 11), (1, 12), (3, 13)")
def locks(c, label):
    rows=q(setup,f"SELECT index_name, lock_type, lock_mode, lock_status, lock_data FROM performance_schema.data_locks WHERE object_name='ident' AND thread_id=(SELECT thread_id FROM performance_schema.threads WHERE processlist_id={c.thread_id()}) ORDER BY index_name, lock_data")
    print(f"  locks held by {label}:"); [print("   ",r) for r in rows]

print("== 1. RR: a plain read first, then a concurrent link commits, then the key read")
reset(); a=conn(); b=conn()
q(a,"SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"); q(a,"START TRANSACTION")
q(a,"SELECT COUNT(*) FROM other")  # the product's plain read: the snapshot starts here
q(b,"INSERT INTO ident (provider_id, account_id) VALUES (1, 14)")  # committed (autocommit)
print("  plain key read:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id"))
print("  locking key read (FOR SHARE):", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id FOR SHARE"))
q(a,"ROLLBACK")

print("== 2. RR: no plain read first: the key read starts the snapshot after the commit")
reset(); a=conn()
q(a,"START TRANSACTION")
q(b,"INSERT INTO ident (provider_id, account_id) VALUES (1, 14)")
print("  plain key read:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id"))
q(a,"ROLLBACK")

print("== 3. RR: a locking statement first (FOR UPDATE on other) does not start the snapshot")
reset(); a=conn()
q(a,"START TRANSACTION")
q(a,"SELECT id FROM other WHERE id = 1 FOR UPDATE")
q(b,"INSERT INTO ident (provider_id, account_id) VALUES (1, 14)")
print("  plain key read:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id"))
q(a,"ROLLBACK")

print("== 4. RC: a plain read first, then a concurrent commit: each statement reads fresh")
reset(); a=conn()
q(a,"SET TRANSACTION ISOLATION LEVEL READ COMMITTED"); q(a,"START TRANSACTION")
q(a,"SELECT COUNT(*) FROM other")
q(b,"INSERT INTO ident (provider_id, account_id) VALUES (1, 14)")
print("  plain key read:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id"))
q(a,"ROLLBACK")

print("== 5. What a FOR SHARE key read locks (RR, index by_provider)")
reset(); a=conn()
q(a,"START TRANSACTION")
q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id FOR SHARE")
locks(a,"FOR SHARE key read, provider 1")
q(b,"SET SESSION innodb_lock_wait_timeout = 1")
for sql in ["INSERT INTO ident (provider_id, account_id) VALUES (1, 20)",
            "INSERT INTO ident (provider_id, account_id) VALUES (2, 21)",
            "UPDATE ident SET account_id = 99 WHERE id = 2",
            "DELETE FROM ident WHERE id = 4"]:
    try: q(b,sql); print("  other session:", sql, "-> ok")
    except Exception as e: print("  other session:", sql, "-> blocked:", e.args[0])
q(a,"ROLLBACK")

print("== 6. FOR SHARE then per-key DELETE: two writers over the same rows (S->X upgrade)")
reset(); a=conn(); b=conn()
q(a,"SET SESSION innodb_lock_wait_timeout = 5"); q(b,"SET SESSION innodb_lock_wait_timeout = 5")
q(a,"START TRANSACTION"); q(b,"START TRANSACTION")
print("  a keys:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id FOR SHARE"))
print("  b keys:", q(b,"SELECT id FROM ident WHERE account_id = 10 ORDER BY id FOR SHARE"))
import threading
res={}
def run(name,c,sql):
    try: q(c,sql); res[name]='ok'
    except Exception as e: res[name]=f"error {e.args[0]}"
t1=threading.Thread(target=run,args=('a',a,"DELETE FROM ident WHERE id = 1"))
t2=threading.Thread(target=run,args=('b',b,"DELETE FROM ident WHERE id = 1"))
t1.start(); time.sleep(0.5); t2.start(); t1.join(); t2.join()
print("  a delete id 1:", res['a']); print("  b delete id 1:", res['b'])
for c in (a,b):
    try: q(c,"ROLLBACK")
    except Exception: pass

print("== 7. FOR UPDATE key read: what it locks (RR)")
reset(); a=conn()
q(a,"START TRANSACTION")
q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id FOR UPDATE")
locks(a,"FOR UPDATE key read, provider 1")
q(a,"ROLLBACK")

print("== 8. RR: plain read first; re-reading keys after the per-key writes still uses the snapshot")
reset(); a=conn()
q(a,"START TRANSACTION"); q(a,"SELECT COUNT(*) FROM other")
q(b,"INSERT INTO ident (provider_id, account_id) VALUES (1, 14)")
q(a,"DELETE FROM ident WHERE id = 1"); q(a,"DELETE FROM ident WHERE id = 3")
print("  plain re-read after writes:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id"))
print("  current read (FOR SHARE) after writes:", q(a,"SELECT id FROM ident WHERE provider_id = 1 ORDER BY id FOR SHARE"))
q(a,"ROLLBACK")
