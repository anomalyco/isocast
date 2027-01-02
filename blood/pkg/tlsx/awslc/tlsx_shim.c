// One SSL_CTX per connection. Only the slot directory is shared. Its platform lock
// protects admission, generation and leases; no lock spans an AWS-LC call.
// No caller pointers survive a call. All error paths return numeric codes.
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <windows.h>
#else
#include <sys/time.h>
#endif
#if defined(__APPLE__)
#include <os/lock.h>
#elif !defined(_WIN32)
#include <pthread.h>
#endif
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/bn.h>
#include <openssl/bytestring.h>
#include <openssl/ec_key.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/mem.h>
#include <openssl/pool.h>
#include <openssl/rand.h>
#include <openssl/sha.h>
#include <openssl/ssl.h>
#include <openssl/x509v3.h>
#if !defined(OPENSSL_IS_AWSLC) || defined(OPENSSL_NO_THREADS)
#error "Thread-safe AWS-LC required"
#endif

enum { TX_HANDLE=-1, TX_CONFIG=-2, TX_FULL=-3, TX_SMALL=-4, TX_TRANSPORT=-5, TX_PENDING=-6,
       TX_CLOSED=-7, TX_PROTOCOL=-8, TX_EMPTY=-9, TX_UNTRUSTED=-10, TX_NAME=-11, TX_EXPIRED=-12,
       TX_DENIED=-13, TX_PIN=-14, TX_FINGERPRINT=-15, TX_MISSING=-16, TX_ALPN=-17, TX_VERSION=-18,
       TX_SRTP=-19, TX_INTERNAL=-20 };
enum { TX_WANT_READ, TX_WANT_WRITE, TX_READY, TX_SHUT };
enum { TX_SLOTS=512, TX_PACKETS=16, TX_MAX_DER=65536, TX_MAX_LIST=4096 };
typedef struct {
    uint8_t *data;
    unsigned mtu, head, count, len[TX_PACKETS];
} Ring;
typedef struct {
    SSL_CTX *ctx;
    SSL *ssl;
    BIO *net;
    BIO_METHOD *method;
    Ring in, out;
    uint8_t *denied, *alpn, pin[32];
    unsigned deny_count, alpn_len, anchors, certs, index;
    uint64_t owner, limit;
    bool dtls, server, verify, pinned, key, ready, busy, retiring;
    int failure;
} Conn;

static struct { Conn *ptr; uint32_t gen; } slots[TX_SLOTS];
#if defined(_WIN32)
static SRWLOCK guard = SRWLOCK_INIT;
static void lock_slots(void) { AcquireSRWLockExclusive(&guard); }
static void unlock_slots(void) { ReleaseSRWLockExclusive(&guard); }
#elif defined(__APPLE__)
static os_unfair_lock guard = OS_UNFAIR_LOCK_INIT;
static void lock_slots(void) { os_unfair_lock_lock(&guard); }
static void unlock_slots(void) { os_unfair_lock_unlock(&guard); }
#else
static pthread_mutex_t guard = PTHREAD_MUTEX_INITIALIZER;
static void lock_slots(void) { pthread_mutex_lock(&guard); }
static void unlock_slots(void) { pthread_mutex_unlock(&guard); }
#endif

static void destroy(Conn *c) {
    SSL_free(c->ssl);
    SSL_CTX_free(c->ctx);
    BIO_free(c->net);
    if (c->method) BIO_meth_free(c->method);
    free(c->in.data); free(c->out.data);
    free(c->denied); free(c->alpn);
    OPENSSL_cleanse(c,sizeof *c);
    free(c);
}
static int result(int rc) { ERR_clear_error(); return rc; }
static Conn *claim(uint64_t h) {
    ERR_clear_error();
    uint32_t i=(uint32_t)h;
    if (i>=TX_SLOTS) return NULL;
    lock_slots();
    Conn *c=slots[i].ptr;
    if (!c || c->busy || c->retiring || slots[i].gen!=(h>>32)) c=NULL;
    else c->busy=true;
    unlock_slots();
    return c;
}
static int done(Conn *c,int rc) {
    lock_slots();
    bool drop=c->retiring;
    if (drop) slots[c->index].ptr=NULL;
    else c->busy=false;
    unlock_slots();
    if (drop) destroy(c);
    return result(rc);
}
static void retire(unsigned i,uint64_t h,uint64_t owner) {
    lock_slots();
    Conn *c=slots[i].ptr;
    if (c && (owner ? c->owner==owner : slots[i].gen==(h>>32))) {
        if (c->busy) { c->retiring=true; c=NULL; }
        else slots[i].ptr=NULL;
    } else c=NULL;
    unlock_slots();
    if (c) destroy(c);
}
void blood_tlsx_free(uint64_t h) {
    if ((uint32_t)h<TX_SLOTS) retire((uint32_t)h,h,0);
    ERR_clear_error();
}
void blood_tlsx_release(uint64_t owner) {
    if (owner) for (unsigned i=0;i<TX_SLOTS;i++) retire(i,0,owner);
    ERR_clear_error();
}
#define TX_CLAIM(h) Conn *c=claim(h); if (!c) return TX_HANDLE
#define TX_ACTIVE(h) TX_CLAIM(h); if (!c->ssl || c->failure) return done(c,c->failure?c->failure:TX_PENDING)
#define TX_OPEN(h) TX_ACTIVE(h); if (!c->ready) return done(c,TX_PENDING)

// Each BIO write occupies a whole packet slot. A short read leaves it intact.
static int push(BIO *b,const char *p,int n) {
    Ring *q=BIO_get_data(b);
    BIO_clear_retry_flags(b);
    if (n<=0 || (unsigned)n>q->mtu) return -1;
    if (q->count==TX_PACKETS) { BIO_set_retry_write(b); return -1; }
    unsigned i=(q->head+q->count)%TX_PACKETS;
    memcpy(q->data+i*q->mtu,p,n);
    q->len[i]=(unsigned)n; q->count++;
    return n;
}
static int pop(BIO *b,char *p,int cap) {
    Ring *q=BIO_get_data(b);
    BIO_clear_retry_flags(b);
    if (!q->count) { BIO_set_retry_read(b); return -1; }
    unsigned n=q->len[q->head];
    if (cap<0 || (unsigned)cap<n) return -1;
    memcpy(p,q->data+q->head*q->mtu,n);
    q->head=(q->head+1)%TX_PACKETS; q->count--;
    return (int)n;
}
static long ctrl(BIO *b,int op,long arg,void *ptr) {
    (void)b; (void)arg; (void)ptr;
    return op==BIO_CTRL_FLUSH;
}
static BIO *packet(Conn *c,Ring *q) {
    q->mtu=(unsigned)c->limit;
    q->data=malloc(TX_PACKETS*q->mtu);
    BIO *b=q->data?BIO_new(c->method):NULL;
    if (b) { BIO_set_data(b,q); BIO_set_init(b,1); }
    return b;
}
static bool attach(Conn *c) {
    BIO *rx=NULL,*tx=NULL;
    if (!c->dtls) {
        if (!BIO_new_bio_pair(&c->net,c->limit,&rx,c->limit)) return false;
        tx=rx;
    } else {
        c->method=BIO_meth_new(BIO_TYPE_DGRAM,"packet");
        if (!c->method || !BIO_meth_set_write(c->method,push) || !BIO_meth_set_read(c->method,pop)
            || !BIO_meth_set_ctrl(c->method,ctrl) || !SSL_set_mtu(c->ssl,(unsigned)c->limit)) return false;
        rx=packet(c,&c->in); tx=packet(c,&c->out);
        if (!rx || !tx) { BIO_free(rx); BIO_free(tx); return false; }
    }
    SSL_set_bio(c->ssl,rx,tx);
    return true;
}

static bool cert_hash(X509 *x,uint8_t *out) {
    unsigned n=0;
    return X509_digest(x,EVP_sha256(),out,&n) && n==32;
}
static bool spki_hash(X509 *x,uint8_t *out) {
    uint8_t *der=NULL;
    int n=i2d_X509_PUBKEY(X509_get_X509_PUBKEY(x),&der);
    if (n>0) SHA256(der,(size_t)n,out);
    OPENSSL_free(der);
    return n>0;
}
// Run during authentication, before Finished. Use the built path, including
// the local anchor, even when the peer omits it from Certificate.
static int verify_chain(X509_STORE_CTX *store,void *arg) {
    Conn *c=arg;
    if (X509_verify_cert(store)!=1) {
        switch (X509_STORE_CTX_get_error(store)) {
        case X509_V_ERR_HOSTNAME_MISMATCH:
        case X509_V_ERR_IP_ADDRESS_MISMATCH: c->failure=TX_NAME; break;
        case X509_V_ERR_CERT_HAS_EXPIRED: c->failure=TX_EXPIRED; break;
        default: c->failure=TX_UNTRUSTED;
        }
        return 0;
    }
    STACK_OF(X509) *chain=X509_STORE_CTX_get0_chain(store);
    uint8_t hash[32];
    if (!sk_X509_num(chain)) c->failure=TX_UNTRUSTED;
    for (size_t i=0;!c->failure && c->deny_count && i<sk_X509_num(chain);i++) {
        if (!cert_hash(sk_X509_value(chain,i),hash)) { c->failure=TX_INTERNAL; break; }
        for (unsigned j=0;j<c->deny_count;j++)
            if (!CRYPTO_memcmp(hash,c->denied+32*j,32)) { c->failure=TX_DENIED; break; }
    }
    if (!c->failure && c->pinned &&
        (!spki_hash(sk_X509_value(chain,0),hash) || CRYPTO_memcmp(hash,c->pin,32))) c->failure=TX_PIN;
    if (c->failure) X509_STORE_CTX_set_error(store,X509_V_ERR_APPLICATION_VERIFICATION);
    return !c->failure;
}
static enum ssl_verify_result_t fingerprint(SSL *s,uint8_t *alert) {
    Conn *c=SSL_get_app_data(s);
    const STACK_OF(CRYPTO_BUFFER) *chain=SSL_get0_peer_certificates(s);
    if (c && c->pinned && sk_CRYPTO_BUFFER_num(chain)) {
        const CRYPTO_BUFFER *leaf=sk_CRYPTO_BUFFER_value(chain,0);
        uint8_t hash[32];
        SHA256(CRYPTO_BUFFER_data(leaf),CRYPTO_BUFFER_len(leaf),hash);
        if (!CRYPTO_memcmp(c->pin,hash,32)) return ssl_verify_ok;
    }
    if (c) c->failure=TX_FINGERPRINT;
    *alert=SSL_AD_BAD_CERTIFICATE;
    return ssl_verify_invalid;
}
static int select_protocol(SSL *s,const uint8_t **out,uint8_t *n,const uint8_t *in,unsigned len,void *arg) {
    (void)s;
    Conn *c=arg;
    uint8_t *p=NULL;
    if (SSL_select_next_proto(&p,n,c->alpn,c->alpn_len,in,len)!=OPENSSL_NPN_NEGOTIATED) {
        c->failure=TX_ALPN;
        return SSL_TLSEXT_ERR_ALERT_FATAL;
    }
    *out=p;
    return SSL_TLSEXT_ERR_OK;
}

static bool setup(Conn *c,int min,int max,bool resume) {
    static const uint16_t algs[]={
        SSL_SIGN_ED25519, SSL_SIGN_ECDSA_SECP256R1_SHA256, SSL_SIGN_ECDSA_SECP384R1_SHA384,
        SSL_SIGN_ECDSA_SECP521R1_SHA512, SSL_SIGN_RSA_PSS_SHA256, SSL_SIGN_RSA_PSS_SHA384,
        SSL_SIGN_RSA_PSS_SHA512, SSL_SIGN_RSA_PKCS1_SHA256, SSL_SIGN_RSA_PKCS1_SHA384,
        SSL_SIGN_RSA_PKCS1_SHA512
    };
    size_t n=sizeof algs/sizeof *algs;
    SSL_CTX *ctx=c->ctx=SSL_CTX_new(c->dtls?DTLS_method():TLS_method());
    if (!ctx || !SSL_CTX_set_min_proto_version(ctx,c->dtls?DTLS1_2_VERSION:min)
        || !SSL_CTX_set_max_proto_version(ctx,c->dtls?DTLS1_2_VERSION:max)
        || !SSL_CTX_set_signing_algorithm_prefs(ctx,algs,n)
        || !SSL_CTX_set_verify_algorithm_prefs(ctx,algs,n)) return false;
    if (!SSL_CTX_set_strict_cipher_list(ctx,
        "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:"
        "ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:"
        "ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305")) return false;
    SSL_CTX_set_max_cert_list(ctx,TX_MAX_DER);
    SSL_CTX_set_verify_depth(ctx,8);
    if (!resume || c->dtls) {
        SSL_CTX_set_options(ctx,SSL_OP_NO_TICKET);
        SSL_CTX_set_session_cache_mode(ctx,SSL_SESS_CACHE_OFF);
        if (!SSL_CTX_set_num_tickets(ctx,0)) return false;
    }
    int mode=SSL_VERIFY_PEER | (c->server?SSL_VERIFY_FAIL_IF_NO_PEER_CERT:0);
    if (c->dtls) {
        SSL_CTX_set_options(ctx,SSL_OP_NO_QUERY_MTU);
        SSL_CTX_set_custom_verify(ctx,mode,fingerprint);
    } else if (c->verify) {
        // Explicit anchors may be enrolled self-signed end entities.
        if (!X509_STORE_set_flags(SSL_CTX_get_cert_store(ctx),X509_V_FLAG_PARTIAL_CHAIN)) return false;
        SSL_CTX_set_verify(ctx,mode,NULL);
        SSL_CTX_set_cert_verify_callback(ctx,verify_chain,c);
    }
    return true;
}
int blood_tlsx_begin(uint64_t owner,bool server,bool auth,int min,int max,bool resume,uint64_t limit,uint64_t *h) {
    ERR_clear_error();
    if (!h) return TX_CONFIG;
    bool dtls=min==DTLS1_2_VERSION && max==min;
    if (!owner || (!dtls && (min<TLS1_2_VERSION || max>TLS1_3_VERSION || min>max))) return TX_VERSION;
    if (dtls?(limit<576 || limit>16384):(limit<32768 || limit>1048576)) return TX_CONFIG;
    Conn *c=calloc(1,sizeof *c);
    if (!c) return TX_INTERNAL;
    c->owner=owner; c->server=server; c->dtls=dtls; c->verify=!server || auth; c->limit=limit;
    if (!setup(c,min,max,resume)) { destroy(c); return result(TX_INTERNAL); }
    lock_slots();
    for (unsigned i=0;i<TX_SLOTS;i++) {
        if (slots[i].ptr || slots[i].gen==UINT32_MAX) continue;
        slots[i].ptr=c; c->index=i;
        *h=((uint64_t)++slots[i].gen<<32)|i;
        unlock_slots();
        return result(0);
    }
    unlock_slots();
    destroy(c);
    return result(TX_FULL);
}

static X509 *certificate(const uint8_t *p,size_t n) {
    if (!n || n>TX_MAX_DER) return NULL;
    const uint8_t *end=p+n;
    X509 *x=d2i_X509(NULL,&p,(long)n);
    if (p==end) return x;
    X509_free(x);
    return NULL;
}
static EVP_PKEY *private_key(const uint8_t *p,size_t n) {
    if (!n || n>TX_MAX_DER) return NULL;
    CBS der;
    CBS_init(&der,p,n);
    EVP_PKEY *key=EVP_parse_private_key(&der);
    if (!CBS_len(&der)) return key;
    EVP_PKEY_free(key);
    return NULL;
}
enum { TX_ANCHOR, TX_DENY_HASH, TX_PEER_PIN, TX_CHAIN, TX_KEY, TX_PROTOCOLS };
int blood_tlsx_config(uint64_t h,int field,const uint8_t *p,size_t n) {
    TX_CLAIM(h);
    if (c->ssl || !p || !n || n>TX_MAX_DER) return done(c,TX_CONFIG);
    int ok=0;
    if (field==TX_ANCHOR || field==TX_CHAIN) {
        X509 *x=certificate(p,n);
        if (x && field==TX_ANCHOR && c->anchors<TX_MAX_LIST) {
            ok=X509_STORE_add_cert(SSL_CTX_get_cert_store(c->ctx),x);
            if (ok) c->anchors++;
        } else if (x && field==TX_CHAIN && c->certs<10) {
            ok=c->certs?SSL_CTX_add1_chain_cert(c->ctx,x):SSL_CTX_use_certificate(c->ctx,x);
            if (ok) c->certs++;
        }
        X509_free(x);
    } else if (field==TX_KEY && c->certs) {
        EVP_PKEY *key=private_key(p,n);
        ok=key && SSL_CTX_use_PrivateKey(c->ctx,key) && SSL_CTX_check_private_key(c->ctx);
        c->key=ok;
        EVP_PKEY_free(key);
    } else if (field==TX_DENY_HASH && n==32 && c->deny_count<TX_MAX_LIST) {
        uint8_t *d=realloc(c->denied,32*(c->deny_count+1));
        if (!d) return done(c,TX_INTERNAL);
        c->denied=d;
        memcpy(d+32*c->deny_count++,p,32);
        ok=1;
    } else if (field==TX_PEER_PIN && n==32) {
        memcpy(c->pin,p,32);
        c->pinned=true; ok=1;
    } else if (field==TX_PROTOCOLS && !c->alpn && n<=65533) {
        c->alpn=malloc(n);
        if (!c->alpn) return done(c,TX_INTERNAL);
        memcpy(c->alpn,p,n);
        c->alpn_len=(unsigned)n;
        if (c->server) SSL_CTX_set_alpn_select_cb(c->ctx,select_protocol,c);
        else if (SSL_CTX_set_alpn_protos(c->ctx,p,(unsigned)n)!=0) {
            free(c->alpn); c->alpn=NULL; c->alpn_len=0;
            return done(c,TX_CONFIG);
        }
        ok=1;
    }
    return done(c,ok?0:TX_CONFIG);
}
static bool names(SSL *s,const uint8_t *p,size_t n,bool sni) {
    if (!n) return true;
    char name[254];
    if (n>=sizeof name || memchr(p,0,n)) return false;
    memcpy(name,p,n); name[n]=0;
    ASN1_OCTET_STRING *ip=a2i_IPADDRESS(name);
    if (ip) {
        ASN1_OCTET_STRING_free(ip);
        return sni || X509_VERIFY_PARAM_set1_ip_asc(SSL_get0_param(s),name);
    }
    ERR_clear_error();
    if (sni) return SSL_set_tlsext_host_name(s,name);
    SSL_set_hostflags(s,X509_CHECK_FLAG_NEVER_CHECK_SUBJECT|X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS);
    return SSL_set1_host(s,name);
}
int blood_tlsx_start(uint64_t h,const uint8_t *sni,size_t sn,const uint8_t *host,size_t hn,int profiles) {
    TX_CLAIM(h);
    if (c->ssl || ((c->server || c->dtls || c->certs) && !c->key)) return done(c,TX_CONFIG);
    if (c->dtls) {
        static const char *const list[]={NULL,"SRTP_AES128_CM_SHA1_80","SRTP_AEAD_AES_128_GCM",
            "SRTP_AES128_CM_SHA1_80:SRTP_AEAD_AES_128_GCM","SRTP_AEAD_AES_128_GCM:SRTP_AES128_CM_SHA1_80"};
        if (!c->pinned || profiles<1 || profiles>4 ||
            SSL_CTX_set_tlsext_use_srtp(c->ctx,list[profiles])!=0) return done(c,TX_CONFIG);
    } else {
        if (c->verify && !c->anchors) return done(c,TX_EMPTY);
        if (!c->server && !hn && !sn && !c->pinned) return done(c,TX_CONFIG);
    }
    if ((sn && !sni) || (hn && !host)) return done(c,TX_CONFIG);
    SSL *s=c->ssl=SSL_new(c->ctx);
    int fail_rc=0;
    if (!s || !SSL_set_app_data(s,c) || !attach(c)) fail_rc=TX_INTERNAL;
    else if (c->server) SSL_set_accept_state(s);
    else {
        SSL_set_connect_state(s);
        if (!names(s,sni,sn,true) || !names(s,hn?host:sni,hn?hn:sn,false)) fail_rc=TX_CONFIG;
    }
    if (fail_rc) {
        SSL_free(c->ssl); c->ssl=NULL;
        BIO_free(c->net); c->net=NULL;
        if (c->method) { BIO_meth_free(c->method); c->method=NULL; }
        free(c->in.data); c->in.data=NULL; c->in.count=0; c->in.head=0;
        free(c->out.data); c->out.data=NULL; c->out.count=0; c->out.head=0;
        return done(c,fail_rc);
    }
    return done(c,0);
}

int blood_tlsx_feed(uint64_t h,bool packet_mode,const uint8_t *p,size_t n) {
    TX_ACTIVE(h);
    if (c->dtls!=packet_mode) return done(c,TX_TRANSPORT);
    if (!n) return done(c,c->dtls?TX_CONFIG:0);
    if (!p) return done(c,TX_CONFIG);
    if (c->dtls) {
        if (n>c->limit) return done(c,TX_SMALL);
        if (c->in.count==TX_PACKETS) return done(c,TX_FULL);
    } else if (n>BIO_ctrl_get_write_guarantee(c->net)) return done(c,TX_FULL);
    BIO *b=c->dtls?SSL_get_rbio(c->ssl):c->net;
    if (BIO_write(b,p,(int)n)!=(int)n) c->failure=TX_INTERNAL;
    return done(c,c->failure);
}
static size_t pending(Conn *c) { return c->dtls?c->out.count:BIO_pending(c->net); }
int blood_tlsx_take(uint64_t h,bool packet_mode,uint8_t *p,size_t n) {
    TX_CLAIM(h);
    if (!c->ssl || c->dtls!=packet_mode) return done(c,TX_TRANSPORT);
    if (!pending(c)) return done(c,0);
    if (!p || !n || (c->dtls && n<c->out.len[c->out.head])) return done(c,TX_SMALL);
    BIO *b=c->dtls?SSL_get_wbio(c->ssl):c->net;
    int r=BIO_read(b,p,(int)(n>c->limit?c->limit:n));
    return done(c,r>0?r:TX_INTERNAL);
}
static int io_error(Conn *c,int r) {
    int e=SSL_get_error(c->ssl,r);
    if (c->failure) return c->failure;
    if (e==SSL_ERROR_WANT_READ || e==SSL_ERROR_WANT_WRITE) return 0;
    if (e==SSL_ERROR_ZERO_RETURN) return TX_CLOSED;
    switch (ERR_GET_REASON(ERR_peek_last_error())) {
    case SSL_R_PEER_DID_NOT_RETURN_A_CERTIFICATE: c->failure=TX_MISSING; break;
    case SSL_R_UNSUPPORTED_PROTOCOL:
    case SSL_R_TLSV1_ALERT_PROTOCOL_VERSION: c->failure=TX_VERSION; break;
    case SSL_R_NO_APPLICATION_PROTOCOL: c->failure=TX_ALPN; break;
    default: c->failure=TX_PROTOCOL;
    }
    return c->failure;
}
int blood_tlsx_step(uint64_t h) {
    TX_ACTIVE(h);
    SSL *s=c->ssl;
    if (pending(c)) return done(c,TX_WANT_WRITE);
    if (!c->ready) {
        int r=SSL_do_handshake(s);
        if (r!=1) {
            int e=io_error(c,r);
            return done(c,e?e:(pending(c)?TX_WANT_WRITE:TX_WANT_READ));
        }
        const uint8_t *p;
        unsigned n;
        SSL_get0_alpn_selected(s,&p,&n);
        if (c->alpn_len && !n) c->failure=TX_ALPN;
        if (c->dtls && !SSL_get_selected_srtp_profile(s)) c->failure=TX_SRTP;
        if (c->failure) return done(c,c->failure);
        c->ready=true;
    } else if (!(SSL_get_shutdown(s)&SSL_RECEIVED_SHUTDOWN)) {
        // Process alerts and post-handshake records without eating application data.
        uint8_t byte=0;
        int r=SSL_peek(s,&byte,1);
        int e=r>0?0:io_error(c,r);
        OPENSSL_cleanse(&byte,1);
        if (e && e!=TX_CLOSED) return done(c,e);
    }
    if (pending(c)) return done(c,TX_WANT_WRITE);
    int state=SSL_get_shutdown(s);
    return done(c,(state&SSL_RECEIVED_SHUTDOWN)?TX_SHUT:state?TX_WANT_READ:TX_READY);
}
int blood_tlsx_read(uint64_t h,uint8_t *p,size_t n) {
    TX_OPEN(h);
    if (!n) return done(c,0);
    if (!p) return done(c,TX_CONFIG);
    if (c->dtls) {
        uint8_t byte=0;
        int r=SSL_peek(c->ssl,&byte,1);
        int e=r>0?0:io_error(c,r);
        OPENSSL_cleanse(&byte,1);
        if (r<=0) return done(c,e);
        if ((size_t)SSL_pending(c->ssl)>n) return done(c,TX_SMALL);
    }
    int r=SSL_read(c->ssl,p,(int)(n>16384?16384:n));
    return done(c,r>0?r:io_error(c,r));
}
int blood_tlsx_write(uint64_t h,const uint8_t *p,size_t n) {
    TX_OPEN(h);
    if (SSL_get_shutdown(c->ssl)) return done(c,TX_CLOSED);
    if (!n) return done(c,0);
    if (!p) return done(c,TX_CONFIG);
    if (c->dtls && n>c->limit-128) return done(c,TX_SMALL);
    if (n>16384) n=16384;
    // Reserve a whole record plus control traffic. Do not start a write that
    // would need the caller to retain the plaintext across WANT_WRITE.
    if (c->dtls ? c->out.count==TX_PACKETS :
        BIO_ctrl_get_write_guarantee(SSL_get_wbio(c->ssl))<n+1024) return done(c,0);
    int r=SSL_write(c->ssl,p,(int)n);
    if (r>0) return done(c,r);
    int e=io_error(c,r);
    if (!e) c->failure=e=TX_PROTOCOL;
    return done(c,e);
}
int blood_tlsx_update(uint64_t h,bool request) {
    TX_OPEN(h);
    if (SSL_version(c->ssl)!=TLS1_3_VERSION) return done(c,TX_VERSION);
    if (SSL_get_shutdown(c->ssl)) return done(c,TX_CLOSED);
    if (pending(c)) return done(c,TX_FULL);
    if (!SSL_key_update(c->ssl,request?SSL_KEY_UPDATE_REQUESTED:SSL_KEY_UPDATE_NOT_REQUESTED)
        || SSL_write(c->ssl,"",0)<0) c->failure=TX_PROTOCOL;
    return done(c,c->failure);
}
int blood_tlsx_export(uint64_t h,const uint8_t *label,size_t len,const uint8_t *ctx,size_t cn,
                      uint8_t *out,size_t n) {
    TX_OPEN(h);
    static const char *const reserved[]={"client finished","server finished","master secret",
                                         "key expansion","extended master secret"};
    if (!len || len>249 || !n || n>4096 || cn>65535) return done(c,TX_CONFIG);
    for (size_t i=0;i<sizeof reserved/sizeof *reserved;i++) {
        size_t m=strlen(reserved[i]);
        if (len>=m && !memcmp(label,reserved[i],m)) return done(c,TX_CONFIG);
    }
    int ok=SSL_export_keying_material(c->ssl,out,n,(const char *)label,len,cn?ctx:NULL,cn,cn!=0);
    if (!ok) OPENSSL_cleanse(out,n);
    return done(c,ok?0:TX_INTERNAL);
}
int blood_tlsx_info(uint64_t h,uint8_t *cipher,size_t cap,unsigned *cl,uint8_t *alpn,size_t ac,
                    unsigned *al,uint8_t *hashes,size_t hc,bool *has_cert) {
    TX_OPEN(h);
    SSL *s=c->ssl;
    const char *name=SSL_get_cipher(s);
    const uint8_t *p;
    SSL_get0_alpn_selected(s,&p,al);
    if (!name || strlen(name)>cap || *al>ac || hc!=64) return done(c,TX_INTERNAL);
    *cl=(unsigned)strlen(name);
    memcpy(cipher,name,*cl);
    if (*al) memcpy(alpn,p,*al);
    X509 *x=SSL_get0_peer_certificate(s);
    *has_cert=x!=NULL;
    if (x && (!cert_hash(x,hashes) || !spki_hash(x,hashes+32))) return done(c,TX_INTERNAL);
    if (!c->dtls) return done(c,SSL_version(s));
    const SRTP_PROTECTION_PROFILE *profile=SSL_get_selected_srtp_profile(s);
    return done(c,profile?(int)profile->id:TX_SRTP);
}
int blood_tlsx_timeout(uint64_t h,uint64_t *us) {
    TX_ACTIVE(h);
    struct timeval t;
    if (!c->dtls || !DTLSv1_get_timeout(c->ssl,&t)) return done(c,0);
    *us=(uint64_t)t.tv_sec*1000000+(uint64_t)t.tv_usec;
    return done(c,1);
}
int blood_tlsx_retry(uint64_t h) {
    TX_ACTIVE(h);
    if (!c->dtls) return done(c,TX_TRANSPORT);
    if (pending(c)) return done(c,TX_FULL);
    int r=DTLSv1_handle_timeout(c->ssl);
    if (r<0 && SSL_get_error(c->ssl,r)==SSL_ERROR_WANT_WRITE) return done(c,TX_FULL);
    if (r<0) c->failure=TX_PROTOCOL;
    return done(c,r<0?c->failure:r);
}
int blood_tlsx_shutdown(uint64_t h) {
    TX_OPEN(h);
    if (SSL_get_shutdown(c->ssl)&SSL_SENT_SHUTDOWN) return done(c,0);
    if (pending(c)) return done(c,TX_FULL);
    int r=SSL_shutdown(c->ssl);
    if (r<0) return done(c,io_error(c,r));
    return done(c,0);
}

static EVP_PKEY *generate_key(bool ed) {
    if (ed) {
        uint8_t seed[32];
        EVP_PKEY *key=RAND_bytes(seed,sizeof seed)?
            EVP_PKEY_new_raw_private_key(EVP_PKEY_ED25519,NULL,seed,sizeof seed):NULL;
        OPENSSL_cleanse(seed,sizeof seed);
        return key;
    }
    EC_KEY *ec=EC_KEY_new_by_curve_name(NID_X9_62_prime256v1);
    EVP_PKEY *key=EVP_PKEY_new();
    if (key && ec && EC_KEY_generate_key(ec) && EVP_PKEY_assign_EC_KEY(key,ec)) return key;
    EC_KEY_free(ec); EVP_PKEY_free(key);
    return NULL;
}
static bool extension(X509 *x,int nid,const char *value) {
    X509_EXTENSION *e=X509V3_EXT_nconf_nid(NULL,NULL,nid,value);
    int ok=e && X509_add_ext(x,e,-1);
    X509_EXTENSION_free(e);
    return ok;
}
// Public helpers request only self-signed leaves. The internal issuer path
// also constructs short-lived chains for offline verification tests.
static bool valid_san_list(const uint8_t *p,size_t n) {
    if (!p || !n || n>512) return false;
    size_t i=0;
    while (i<n) {
        size_t start=i;
        while (i<n && p[i]!=',') i++;
        size_t len=i-start;
        const uint8_t *tok=p+start;
        if (len==13 && !memcmp(tok,"DNS:localhost",13)) {
            /* allowed */
        } else if (len>3 && len<=48 && !memcmp(tok,"IP:",3)) {
            for (size_t j=3;j<len;j++) {
                uint8_t c=tok[j];
                bool ok=(c>='0' && c<='9') || (c>='a' && c<='f') || (c>='A' && c<='F') || c=='.' || c==':';
                if (!ok) return false;
            }
        } else {
            return false;
        }
        if (i<n) { i++; if (i==n) return false; }
    }
    return true;
}
static int generate_cert(bool ed,bool ca,bool server_eku,const char *san,int lifetime,
                         const uint8_t *issuer,size_t in,const uint8_t *secret,size_t sn,
                         uint8_t *cert,size_t cap,uint8_t *key,size_t kn,unsigned *written) {
    ERR_clear_error();
    int rc=TX_INTERNAL;
    X509 *x=X509_new(), *parent=certificate(issuer,in);
    EVP_PKEY *k=generate_key(ed), *signer=private_key(secret,sn);
    BIGNUM *serial=BN_new();
    CBB b;
    CBB_zero(&b);
    const char *cn=ca?(in?"Intermediate":"Root"):"ephemeral";
    if (!x || !k || !serial || ((in || sn) && (!parent || !signer || !X509_check_private_key(parent,signer)))
        || !BN_rand(serial,128,BN_RAND_TOP_ONE,BN_RAND_BOTTOM_ANY)
        || !BN_to_ASN1_INTEGER(serial,X509_get_serialNumber(x)) || !X509_set_version(x,2)
        || !X509_set_pubkey(x,k) || !X509_gmtime_adj(X509_getm_notBefore(x),-3600)
        || !X509_gmtime_adj(X509_getm_notAfter(x),lifetime)
        || !X509_NAME_add_entry_by_txt(X509_get_subject_name(x),"CN",MBSTRING_ASC,(const uint8_t *)cn,-1,-1,0)
        || !X509_set_issuer_name(x,X509_get_subject_name(parent?parent:x))
        || !extension(x,NID_basic_constraints,ca?"critical,CA:TRUE":"critical,CA:FALSE")
        || !extension(x,NID_key_usage,ca?"critical,keyCertSign":"critical,digitalSignature")
        || (server_eku && !extension(x,NID_ext_key_usage,"serverAuth"))
        || (!ca && !extension(x,NID_subject_alt_name,san))) goto end;
    EVP_PKEY *signing=signer?signer:k;
    if (X509_sign(x,signing,EVP_PKEY_id(signing)==EVP_PKEY_ED25519?NULL:EVP_sha256())<=0) goto end;
    int len=i2d_X509(x,NULL);
    if (len<=0 || (size_t)len>cap || i2d_X509(x,&cert)!=len || !CBB_init_fixed(&b,key,kn)
        || !EVP_marshal_private_key(&b,k) || !CBB_flush(&b)) goto end;
    *written=(unsigned)CBB_len(&b);
    rc=len;
end:
    if (rc<0 && kn) OPENSSL_cleanse(key,kn);
    CBB_cleanup(&b); BN_free(serial);
    EVP_PKEY_free(k); EVP_PKEY_free(signer);
    X509_free(x); X509_free(parent);
    return result(rc);
}
int blood_tlsx_generate(bool ed,bool ca,int lifetime,const uint8_t *issuer,size_t in,
                        const uint8_t *secret,size_t sn,uint8_t *cert,size_t cap,
                        uint8_t *key,size_t kn,unsigned *written) {
    return generate_cert(ed,ca,false,"DNS:localhost,IP:127.0.0.1,IP:::1",lifetime,issuer,in,secret,sn,cert,cap,key,kn,written);
}
int blood_tlsx_generate_san(int lifetime,const uint8_t *san,size_t san_len,
                            uint8_t *cert,size_t cap,uint8_t *key,size_t kn,unsigned *written) {
    if (lifetime<=0 || lifetime>86400*30) return TX_CONFIG;
    char buf[513];
    if (!san_len) {
        const char *def="DNS:localhost,IP:127.0.0.1,IP:::1";
        memcpy(buf,def,strlen(def)+1);
    } else {
        if (!valid_san_list(san,san_len)) return TX_CONFIG;
        memcpy(buf,san,san_len);
        buf[san_len]=0;
    }
    return generate_cert(false,false,true,buf,lifetime,NULL,0,NULL,0,cert,cap,key,kn,written);
}
