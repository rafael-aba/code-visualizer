import postgresql from "devicon/icons/postgresql/postgresql-original.svg";
import mysql from "devicon/icons/mysql/mysql-original.svg";
import mariadb from "devicon/icons/mariadb/mariadb-original.svg";
import sqlite from "devicon/icons/sqlite/sqlite-original.svg";
import sqlserver from "devicon/icons/microsoftsqlserver/microsoftsqlserver-original.svg";
import oracle from "devicon/icons/oracle/oracle-original.svg";
import mongodb from "devicon/icons/mongodb/mongodb-original.svg";
import redis from "devicon/icons/redis/redis-original.svg";
import type { Engine } from "./types";

export const LOGOS: Record<Engine, string | null> = {
  postgresql, mysql, mariadb, sqlite, sqlserver, oracle, mongodb, redis, unknown: null,
};
